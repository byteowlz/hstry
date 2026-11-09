use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn card(snippets: Vec<&str>) -> SessionCard {
    SessionCard {
        conversation_id: Uuid::nil(),
        title: "launchd vs Ghostty".into(),
        harness: "pi".into(),
        workspace: "/repo".into(),
        updated: "2026-10-30".into(),
        snippets: snippets.into_iter().map(str::to_string).collect(),
    }
}

fn session(rank: usize, probability: Option<f32>, strength: Option<f32>) -> SessionMatch {
    SessionMatch {
        conversation_id: Uuid::from_u128(rank as u128),
        readable_id: None,
        title: Some(format!("session {rank}")),
        workspace: None,
        source_id: "pi".into(),
        harness: "pi".into(),
        updated_at: None,
        message_idx: 0,
        snippet: "evidence".into(),
        snippets: vec![],
        lexical_rank: rank,
        decision: probability.map(|match_probability| DecisionVerdict {
            match_probability,
            strength,
            evidence_index: None,
            evidence_probability: None,
        }),
    }
}

#[test]
fn request_body_keeps_declared_field_and_option_order() {
    let body = request_body("why ghostty dies", &card(vec!["a", "b"]), "vllm-sr/d3-lite").unwrap();
    let text = String::from_utf8(body).unwrap();
    // Field order is model input: state before questions, matches/strength/evidence.
    let positions = [
        text.find("\"model\"").unwrap(),
        text.find("\"state\"").unwrap(),
        text.find("\"query\"").unwrap(),
        text.find("\"session\"").unwrap(),
        text.find("\"snippets\"").unwrap(),
        text.find("\"questions\"").unwrap(),
        text.find("\"matches\"").unwrap(),
        text.find("\"strength\"").unwrap(),
        text.find("\"evidence\"").unwrap(),
    ];
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "unexpected key order: {text}"
    );
    // Choice options are ordered s0, s1, none - not sorted alphabetically.
    let s0 = text.find("\"s0\"").unwrap();
    let s1 = text.find("\"s1\"").unwrap();
    let none = text.find("\"none\"").unwrap();
    assert!(s0 < s1 && s1 < none, "option order moved: {text}");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["model"], "vllm-sr/d3-lite");
    assert_eq!(value["questions"]["matches"]["type"], "noul");
    assert_eq!(value["questions"]["strength"]["type"], "score");
    assert_eq!(value["questions"]["evidence"]["type"], "choice");
    assert_eq!(
        value["questions"]["strength"]["criteria"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
}

#[test]
fn verdict_parses_answers_and_rejects_a_missing_match_answer() {
    let body = r#"{"model":"m","answers":{
        "matches":{"type":"noul","noul":0.75},
        "strength":{"type":"score","score":2.98,"confidence":0.15},
        "evidence":{"type":"choice","choice":"s2","probabilities":{"s2":0.71},"confidence":0.62}},
        "usage":{"input_tokens":930,"output_tokens":0}}"#;
    let verdict = parse_verdict(body).unwrap();
    assert!((verdict.match_probability - 0.75).abs() < 1e-6);
    assert_eq!(verdict.strength, Some(2.98));
    assert_eq!(verdict.evidence_index, Some(2));
    assert_eq!(verdict.evidence_probability, Some(0.62));

    let absent = r#"{"answers":{"evidence":{"choice":"s1"}}}"#;
    assert!(parse_verdict(absent).is_err());
    assert!(parse_verdict("not json").is_err());
    // An explicit "none" choice is an abstention, not an index.
    let none =
        parse_verdict(r#"{"answers":{"matches":{"noul":0.2},"evidence":{"choice":"none"}}}"#)
            .unwrap();
    assert_eq!(none.evidence_index, None);
}

#[test]
fn ranking_prefers_probability_then_strength_then_lexical_order() {
    let mut sessions = vec![
        session(1, Some(0.40), Some(1.0)),
        session(2, Some(0.90), Some(0.0)),
        session(3, Some(0.40), Some(3.0)),
        session(4, None, None),
        session(5, Some(0.40), Some(1.0)),
    ];
    rank(&mut sessions);
    let ids: Vec<u128> = sessions
        .iter()
        .map(|s| s.conversation_id.as_u128())
        .collect();
    assert_eq!(ids, vec![2, 3, 1, 5, 4]);
}

#[test]
fn threshold_keeps_lexical_rows_and_rescues_the_best_judged_row() {
    let mut sessions = vec![
        session(1, Some(0.20), None),
        session(2, Some(0.10), None),
        session(3, None, None),
    ];
    rank(&mut sessions);
    let (kept, below, rescued) = split_threshold(sessions, 0.3);
    assert!(
        rescued,
        "best candidate must be rescued, never an empty report"
    );
    assert_eq!(
        kept.len(),
        2,
        "rescued row plus lexical row without a verdict"
    );
    assert_eq!(below.len(), 1);
    assert_eq!(kept[0].conversation_id.as_u128(), 1);

    let sessions = vec![session(1, Some(0.9), None), session(2, Some(0.1), None)];
    let (kept, below, rescued) = split_threshold(sessions, 0.3);
    assert!(!rescued);
    assert_eq!(kept.len(), 1);
    assert_eq!(below.len(), 1);
}

#[test]
fn token_sources_resolve_without_embedding_secrets_in_config() {
    temp_env::with_var("HSTRY_DECISION_TOKEN_TEST_ENV", Some("from-env"), || {
        assert_eq!(
            resolve_token("env:HSTRY_DECISION_TOKEN_TEST_ENV").unwrap(),
            "from-env"
        );
        assert!(resolve_token("env:HSTRY_DECISION_TOKEN_TEST_ABSENT").is_err());
    });
    assert_eq!(
        resolve_token("literal-token-1234").unwrap(),
        "literal-token-1234"
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    std::fs::write(&path, " file-token \n").unwrap();
    assert_eq!(
        resolve_token(&format!("file:{}", path.display())).unwrap(),
        "file-token"
    );
    assert!(resolve_token("file:/nonexistent/hstry-token").is_err());
}

/// Minimal single-request HTTP server: proves the client path, bearer header and
/// body shape without depending on an external engine.
async fn serve_once(response_body: String) -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer).to_string();
            if let Some(headers_end) = text.find("\r\n\r\n") {
                let length = text[..headers_end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if buffer.len() >= headers_end + 4 + length {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&buffer).to_string();
        let body = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        socket.write_all(body.as_bytes()).await.unwrap();
        text
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn client_posts_a_system_one_request_with_bearer_auth() {
    let response = r#"{"answers":{
        "matches":{"type":"noul","noul":0.75},
        "strength":{"type":"score","score":2.98},
        "evidence":{"type":"choice","choice":"s1","confidence":0.62}}}"#;
    let (endpoint, server) = serve_once(response.to_string()).await;
    let config = DecisionConfig {
        enabled: true,
        endpoint,
        model: "vllm-sr/d3-lite".into(),
        token: Some("test-token-value".into()),
        timeout_ms: 5_000,
        ..DecisionConfig::default()
    };
    let client = DecisionClient::from_config(&config).unwrap().unwrap();
    let verdict = client
        .judge("why ghostty dies", &card(vec!["first", "second"]))
        .await
        .unwrap();
    assert!((verdict.match_probability - 0.75).abs() < 1e-6);
    assert_eq!(verdict.evidence_index, Some(1));

    let request = server.await.unwrap();
    assert!(
        request.starts_with("POST /v1/systemone HTTP/1.1"),
        "{request}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer test-token-value"),
        "{request}"
    );
    let body = request.split("\r\n\r\n").nth(1).unwrap();
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(value["model"], "vllm-sr/d3-lite");
    assert_eq!(value["state"]["query"], "why ghostty dies");
    assert_eq!(value["state"]["snippets"][1], "second");
}

#[tokio::test]
async fn client_discovers_the_model_id_once_and_reports_rejections() {
    let listing = r#"{"object":"list","data":[{"id":"vllm-sr/d3-lite","object":"model"}]}"#;
    let (endpoint, server) = serve_once(listing.to_string()).await;
    let config = DecisionConfig {
        enabled: true,
        endpoint: endpoint.clone(),
        model: String::new(),
        token: None,
        timeout_ms: 5_000,
        ..DecisionConfig::default()
    };
    let client = DecisionClient::from_config(&config).unwrap().unwrap();
    assert_eq!(client.model().await.unwrap(), "vllm-sr/d3-lite");
    server.await.unwrap();

    let (endpoint, server) = serve_once(r#"{"error":{"type":"unauthorized"}}"#.to_string()).await;
    let config = DecisionConfig {
        enabled: true,
        endpoint,
        model: "vllm-sr/d3-lite".into(),
        timeout_ms: 5_000,
        ..DecisionConfig::default()
    };
    let client = DecisionClient::from_config(&config).unwrap().unwrap();
    let error = client.judge("q", &card(vec!["a"])).await.unwrap_err();
    assert!(error.to_string().contains("rejected (200)") || error.to_string().contains("missing"));
    server.await.unwrap();
}

#[tokio::test]
async fn unreachable_endpoint_is_an_error_not_a_zero_score() {
    // Bind and drop to obtain a port nobody is listening on.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let config = DecisionConfig {
        enabled: true,
        endpoint: format!("http://{addr}"),
        model: "vllm-sr/d3-lite".into(),
        timeout_ms: 1_000,
        ..DecisionConfig::default()
    };
    let client = DecisionClient::from_config(&config).unwrap().unwrap();
    assert!(client.judge("q", &card(vec!["a"])).await.is_err());
}
