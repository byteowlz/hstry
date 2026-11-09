//! End-to-end decision recall: real database, real HTTP client, mock decision
//! service. Proves the retrieval -> card -> System One -> ranking path.
use hstry_core::{
    Database,
    config::DecisionConfig,
    db::SearchOptions,
    decision::{SessionRecallOptions, parse_verdict},
    models::{Conversation, Message, Source},
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OPENER_LAUNCHD: &str =
    "the editor keeps dying whenever a launchd plist is loaded, find out why";

async fn fixture() -> anyhow::Result<(tempfile::TempDir, Database)> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("decision.db")).await?;
    db.upsert_source(&Source {
        id: "lab:pi".into(),
        adapter: "pi".into(),
        path: None,
        last_sync_at: None,
        config: json!({}),
    })
    .await?;
    let sessions = [
        (
            "00000000-0000-4000-8000-000000000001",
            "launchd plist kills the editor",
            vec![
                OPENER_LAUNCHD,
                "Cortex XDR kills the editor and its whole process tree when a launchd plist is created or loaded.",
                "we removed the embedded agent and the editor stopped being killed on launchd bootstrap",
            ],
        ),
        (
            "00000000-0000-4000-8000-000000000002",
            "database migration cleanup",
            vec![
                "clean up the migration runner and drop the unused table",
                "sqlx migrations now run from the embedded set",
                "cargo test passes for the migration module",
            ],
        ),
        (
            "00000000-0000-4000-8000-000000000003",
            "plist reader unit tests",
            vec![
                "add unit tests for the editor plugin and the binary plist reader",
                "the parser handles the trailer and the offset table",
                "no launchd involvement here",
            ],
        ),
    ];
    for (id, title, messages) in sessions {
        let conv: Conversation = serde_json::from_value(json!({
            "id": id, "source_id": "lab:pi", "title": title, "external_id": id,
            "readable_id": title.replace(' ', "-"),
            "created_at": "2026-01-01T00:00:00Z", "workspace": "/fixture",
            "model": "fixture-model", "harness": "pi", "metadata": {}
        }))?;
        db.upsert_conversation(&conv).await?;
        for (idx, content) in messages.into_iter().enumerate() {
            let msg: Message = serde_json::from_value(json!({
                "id": uuid::Uuid::new_v4(), "conversation_id": conv.id, "idx": idx,
                "role": if idx == 0 { "user" } else { "assistant" },
                "content": content, "parts_json": [], "metadata": {},
                "created_at": "2026-01-01T00:00:00Z"
            }))?;
            db.insert_message(&msg).await?;
        }
    }
    Ok((dir, db))
}

/// Serves `GET /v1/models` and any number of `POST /v1/systemone` calls until
/// the test drops the listener. Probabilities follow the session title so the
/// ranking under test is deterministic.
async fn decision_service() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 8192];
                let (headers, body) = loop {
                    let Ok(read) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buffer.len() >= end + 4 + length {
                            break (text[..end].to_string(), text[end + 4..].to_string());
                        }
                    }
                };
                let response = if headers.starts_with("GET /v1/models") {
                    json!({"object":"list","data":[{"id":"mock/d3-lite","object":"model"}]})
                } else if headers.starts_with("POST /v1/systemone") {
                    let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let title = request["state"]["session"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase();
                    let probability = if title.contains("launchd") {
                        0.91
                    } else {
                        0.04
                    };
                    json!({"model":"mock/d3-lite","answers":{
                        "matches":{"type":"noul","noul":probability},
                        "strength":{"type":"score","score":if probability > 0.5 { 3.4 } else { 0.2 }},
                        "evidence":{"type":"choice","choice":"s0","confidence":0.8}}})
                } else {
                    json!({"error":"unexpected route"})
                };
                let text = response.to_string();
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            text.len(),
                            text
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    format!("http://{addr}")
}

fn options(endpoint: String) -> SessionRecallOptions {
    SessionRecallOptions {
        decide: true,
        candidates: 8,
        snippets: 3,
        snippet_chars: 300,
        min_probability: 0.3,
        decision: DecisionConfig {
            enabled: true,
            endpoint,
            model: String::new(),
            token: None,
            timeout_ms: 5_000,
            ..DecisionConfig::default()
        },
    }
}

const QUERY: &str =
    "the session where we worked out why the editor is killed when a launchd plist is loaded";

#[tokio::test]
async fn decision_scores_rank_the_remembered_session_first() -> anyhow::Result<()> {
    let (_dir, db) = fixture().await?;
    let endpoint = decision_service().await;
    let report = db
        .recall_sessions(QUERY, SearchOptions::default(), &options(endpoint))
        .await?;

    assert_eq!(report.model.as_deref(), Some("mock/d3-lite"));
    assert!(!report.degraded);
    assert!(report.attempts.iter().any(|a| a == "decision:mock/d3-lite"));
    let top = &report.sessions[0];
    assert_eq!(top.title.as_deref(), Some("launchd plist kills the editor"));
    assert!((top.probability() - 0.91).abs() < 1e-6);
    let verdict = top.decision.as_ref().unwrap();
    assert_eq!(verdict.strength, Some(3.4));
    assert_eq!(verdict.evidence_index, Some(0));
    // The opener leads the card, so the evidence the model picked is reachable.
    assert_eq!(top.snippet, OPENER_LAUNCHD);
    // The scored distractor is filtered but still reported, never dropped
    // silently.
    assert_eq!(report.sessions.len(), 1, "{:?}", report.sessions);
    assert!(
        report.below_threshold.iter().any(|s| s.probability() > 0.0),
        "scored but below-threshold sessions must be reported: {:?}",
        report.below_threshold
    );
    Ok(())
}

#[tokio::test]
async fn without_the_decision_stage_order_stays_lexical() -> anyhow::Result<()> {
    let (_dir, db) = fixture().await?;
    let mut recall = options("http://127.0.0.1:1".into());
    recall.decide = false;
    let report = db
        .recall_sessions(QUERY, SearchOptions::default(), &recall)
        .await?;
    assert!(report.decisions_empty());
    assert!(report.model.is_none());
    assert!(!report.degraded);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("decision recall disabled"))
    );
    assert!(!report.sessions.is_empty());
    Ok(())
}

#[tokio::test]
async fn unreachable_decision_service_degrades_instead_of_failing() -> anyhow::Result<()> {
    let (_dir, db) = fixture().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    drop(listener);
    let mut recall = options(format!("http://{addr}"));
    recall.decision.timeout_ms = 1_000;
    let report = db
        .recall_sessions(QUERY, SearchOptions::default(), &recall)
        .await?;
    assert!(report.degraded);
    assert!(report.decisions_empty());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("decision model unavailable")),
        "{:?}",
        report.warnings
    );
    // Lexical candidates survive: a missing model is never a false absence.
    assert!(!report.sessions.is_empty());
    Ok(())
}

#[test]
fn a_rejected_response_is_an_error_not_a_low_score() {
    assert!(parse_verdict(r#"{"error":{"type":"unauthorized"}}"#).is_err());
}
