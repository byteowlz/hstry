use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::db::{SearchMode, SearchOptions};
use crate::models::SearchHit;
use crate::paths::service_port_path;

// Tonic-generated code emits lint attributes and Default::default() calls.
// ast-grep-ignore: rust-no-clippy-allow
#[expect(clippy::allow_attributes)]
// ast-grep-ignore: rust-no-clippy-allow
#[expect(clippy::default_trait_access)]
// `#[allow]` (not `#[expect]`) because this lint fires on the CI clippy but not
// on every toolchain the crate is built with locally.
// ast-grep-ignore: rust-no-clippy-allow
#[allow(clippy::double_must_use)]
pub mod proto {
    tonic::include_proto!("hstry.service");
}

pub use proto::read_service_client::ReadServiceClient;
pub use proto::read_service_server::{ReadService, ReadServiceServer};
pub use proto::search_service_client::SearchServiceClient;
pub use proto::search_service_server::{SearchService, SearchServiceServer};
pub use proto::write_service_client::WriteServiceClient;
pub use proto::write_service_server::{WriteService, WriteServiceServer};

/// Maximum gRPC message size (encode and decode) for the internal service.
///
/// Tonic defaults to a 4 MiB decode limit, which a single search response can
/// exceed once many hits each carry their full message content. Raise it so
/// large result sets round-trip without tripping "decoded message length too
/// large".
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

pub fn search_mode_to_proto(mode: SearchMode) -> proto::SearchMode {
    match mode {
        SearchMode::Auto => proto::SearchMode::Auto,
        SearchMode::NaturalLanguage => proto::SearchMode::Natural,
        SearchMode::Code => proto::SearchMode::Code,
        SearchMode::Exact => proto::SearchMode::Exact,
        SearchMode::Needle => proto::SearchMode::Needle,
        SearchMode::Regex => proto::SearchMode::Regex,
        SearchMode::Recent => proto::SearchMode::Recent,
        SearchMode::Broad => proto::SearchMode::Natural,
    }
}

pub fn search_mode_from_proto(mode: i32) -> SearchMode {
    match proto::SearchMode::try_from(mode) {
        Ok(proto::SearchMode::Natural) => SearchMode::NaturalLanguage,
        Ok(proto::SearchMode::Code) => SearchMode::Code,
        Ok(proto::SearchMode::Exact) => SearchMode::Exact,
        Ok(proto::SearchMode::Needle) => SearchMode::Needle,
        Ok(proto::SearchMode::Regex) => SearchMode::Regex,
        Ok(proto::SearchMode::Recent) => SearchMode::Recent,
        _ => SearchMode::Auto,
    }
}

pub fn search_request_to_opts(request: &proto::SearchRequest) -> SearchOptions {
    SearchOptions {
        visibility: (!request.caller_cwd.is_empty()).then(|| crate::privacy::Caller {
            cwd: request.caller_cwd.clone(),
            session_id: (!request.caller_session_id.is_empty())
                .then(|| request.caller_session_id.clone()),
        }),
        source_id: if request.source.is_empty() {
            None
        } else {
            Some(request.source.clone())
        },
        workspace: if request.workspace.is_empty() {
            None
        } else {
            Some(request.workspace.clone())
        },
        limit: if request.limit > 0 {
            Some(request.limit)
        } else {
            None
        },
        offset: if request.offset > 0 {
            Some(request.offset)
        } else {
            None
        },
        mode: search_mode_from_proto(request.mode),
        after: ts_from_ms(request.after_ms),
        before: ts_from_ms(request.before_ms),
        role: if request.role.is_empty() {
            None
        } else {
            Some(request.role.clone())
        },
        model: if request.model.is_empty() {
            None
        } else {
            Some(request.model.clone())
        },
        harness: if request.harness.is_empty() {
            None
        } else {
            Some(request.harness.clone())
        },
        tag: if request.tag.is_empty() {
            None
        } else {
            Some(request.tag.clone())
        },
    }
}

fn search_request_from_opts(query: &str, opts: &SearchOptions) -> proto::SearchRequest {
    let caller = opts
        .visibility
        .clone()
        .or_else(crate::privacy::current_caller);
    proto::SearchRequest {
        caller_cwd: caller.as_ref().map(|c| c.cwd.clone()).unwrap_or_default(),
        caller_session_id: caller.and_then(|c| c.session_id).unwrap_or_default(),
        query: query.to_string(),
        limit: opts.limit.unwrap_or(0),
        offset: opts.offset.unwrap_or(0),
        source: opts.source_id.clone().unwrap_or_default(),
        workspace: opts.workspace.clone().unwrap_or_default(),
        mode: search_mode_to_proto(opts.mode) as i32,
        after_ms: opts.after.map_or(0, |dt| dt.timestamp_millis()),
        before_ms: opts.before.map_or(0, |dt| dt.timestamp_millis()),
        role: opts.role.clone().unwrap_or_default(),
        model: opts.model.clone().unwrap_or_default(),
        harness: opts.harness.clone().unwrap_or_default(),
        tag: opts.tag.clone().unwrap_or_default(),
        raw: true,
        max_chars: 0,
        snippet_chars: 0,
    }
}

pub async fn try_service_search(
    query: &str,
    opts: &SearchOptions,
) -> crate::Result<Option<Vec<SearchHit>>> {
    Ok(try_service_search_report(query, opts)
        .await?
        .map(|r| r.hits))
}

pub async fn try_service_search_report(
    query: &str,
    opts: &SearchOptions,
) -> crate::Result<Option<crate::recall::SearchReport>> {
    if std::env::var("HSTRY_NO_SERVICE").is_ok() {
        return Ok(None);
    }

    // Try to connect (Unix socket first, then TCP)
    let Some(mut client) = try_connect_search_client().await else {
        return Ok(None);
    };

    let request = search_request_from_opts(query, opts);
    // Distinguish "couldn't reach the service" (return None so the caller can
    // report it as unavailable) from "the service answered with an error"
    // (surface the real cause instead of masking it as "service unavailable").
    let response = match client.search(request).await {
        Ok(response) => response,
        Err(status) => {
            return Err(crate::Error::Other(format!(
                "search service error: {}",
                status.message()
            )));
        }
    };

    let response = response.into_inner();
    if response.visibility_version != 1 {
        return Err(crate::Error::Other("Search service predates privacy filtering; restart it with the current binary or use HSTRY_NO_SERVICE=1".into()));
    }
    if response.envelope_json.is_empty() {
        return Err(crate::Error::Other(
            "Search service predates recall protocol; restart it with the current binary".into(),
        ));
    }
    let envelope: serde_json::Value = serde_json::from_str(&response.envelope_json)?;
    Ok(Some(serde_json::from_value(envelope["result"].clone())?))
}

/// Try to connect to the search service.
/// Attempts Unix socket first (if available), then falls back to TCP.
async fn try_connect_search_client() -> Option<SearchServiceClient<tonic::transport::Channel>> {
    // Try Unix socket first (more secure)
    #[cfg(unix)]
    {
        use crate::paths::service_socket_path;
        let socket_path = service_socket_path();
        if socket_path.exists()
            && let Some(client) = try_connect_unix(&socket_path).await
        {
            return Some(client);
        }
    }

    // Fall back to TCP
    let port = if let Ok(value) = std::env::var("HSTRY_SERVICE_PORT") {
        value.parse::<u16>().ok()
    } else {
        read_port_from_paths()
    };

    let port = port?;
    let endpoint = format!("http://127.0.0.1:{port}");
    SearchServiceClient::connect(endpoint).await.ok().map(|c| {
        c.max_decoding_message_size(MAX_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_MESSAGE_SIZE)
    })
}

#[cfg(unix)]
async fn try_connect_unix(
    socket_path: &std::path::Path,
) -> Option<SearchServiceClient<tonic::transport::Channel>> {
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;
    use tonic::transport::Endpoint;

    let socket_path = socket_path.to_path_buf();

    // Create a channel that connects via Unix socket
    // The URI scheme doesn't matter, we override the connector
    let channel = Endpoint::from_static("http://[::]:0")
        .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
            let path = socket_path.clone();
            async move {
                // Connect to Unix socket and wrap in TokioIo for hyper compatibility
                let stream = UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await
        .ok()?;

    Some(
        SearchServiceClient::new(channel)
            .max_decoding_message_size(MAX_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_MESSAGE_SIZE),
    )
}

fn read_port_from_paths() -> Option<u16> {
    let mut paths = Vec::new();

    let primary = service_port_path();
    paths.push(primary);

    if let Some(home) = dirs::home_dir() {
        let state_fallback = home
            .join(".local")
            .join("state")
            .join("hstry")
            .join("service.port");
        paths.push(state_fallback);

        let config_fallback = home.join(".config").join("hstry").join("service.port");
        paths.push(config_fallback);
    }

    for path in paths {
        if let Ok(content) = std::fs::read_to_string(&path)
            && let Ok(port) = content.trim().parse::<u16>()
        {
            return Some(port);
        }
    }

    None
}

fn ts_ms(dt: Option<DateTime<Utc>>) -> i64 {
    dt.map_or(0, |v| v.timestamp_millis())
}

fn ts_from_ms(value: i64) -> Option<DateTime<Utc>> {
    if value <= 0 {
        None
    } else {
        chrono::DateTime::from_timestamp_millis(value).map(|dt| dt.with_timezone(&Utc))
    }
}

pub fn hit_to_proto(hit: &SearchHit) -> proto::SearchHit {
    proto::SearchHit {
        message_id: hit.message_id.to_string(),
        conversation_id: hit.conversation_id.to_string(),
        message_idx: hit.message_idx,
        role: hit.role.to_string(),
        content: hit.source_content.as_ref().unwrap_or(&hit.content).clone(),
        snippet: hit.snippet.clone(),
        created_at_ms: ts_ms(hit.created_at),
        conv_created_at_ms: hit.conv_created_at.timestamp_millis(),
        conv_updated_at_ms: ts_ms(hit.conv_updated_at),
        score: hit.score,
        source_id: hit.source_id.clone(),
        external_id: hit.external_id.clone().unwrap_or_default(),
        readable_id: hit.readable_id.clone().unwrap_or_default(),
        title: hit.title.clone().unwrap_or_default(),
        workspace: hit.workspace.clone().unwrap_or_default(),
        source_adapter: hit.source_adapter.clone(),
        source_path: hit.source_path.clone().unwrap_or_default(),
        host: hit.host.clone().unwrap_or_default(),
        provenance_json: serde_json::to_string(&hit.provenance).unwrap_or_default(),
        match_position: hit.match_position.map(|p| p as u64),
    }
}

pub fn hit_from_proto(hit: proto::SearchHit) -> SearchHit {
    SearchHit {
        message_id: Uuid::parse_str(&hit.message_id).unwrap_or_default(),
        conversation_id: Uuid::parse_str(&hit.conversation_id).unwrap_or_default(),
        message_idx: hit.message_idx,
        role: hit.role.as_str().into(),
        content: hit.content,
        source_content: None,
        snippet: hit.snippet,
        match_position: hit.match_position.map(|p| p as usize),
        provenance: serde_json::from_str(&hit.provenance_json).unwrap_or_default(),
        created_at: ts_from_ms(hit.created_at_ms),
        conv_created_at: ts_from_ms(hit.conv_created_at_ms).unwrap_or_else(Utc::now),
        conv_updated_at: ts_from_ms(hit.conv_updated_at_ms),
        score: hit.score,
        source_id: hit.source_id,
        external_id: if hit.external_id.is_empty() {
            None
        } else {
            Some(hit.external_id)
        },
        readable_id: if hit.readable_id.is_empty() {
            None
        } else {
            Some(hit.readable_id)
        },
        title: if hit.title.is_empty() {
            None
        } else {
            Some(hit.title)
        },
        workspace: if hit.workspace.is_empty() {
            None
        } else {
            Some(hit.workspace)
        },
        source_adapter: hit.source_adapter,
        source_path: if hit.source_path.is_empty() {
            None
        } else {
            Some(hit.source_path)
        },
        host: if hit.host.is_empty() {
            None
        } else {
            Some(hit.host)
        },
        occurrences: None,
    }
}

// ============================================================================
// Write Service Conversions
// ============================================================================

use crate::models::{Conversation, Message, MessageEvent, MessageRole};
use crate::parts::Sender;

/// Convert proto Conversation to domain model.
pub fn conversation_from_proto(proto: proto::Conversation) -> Conversation {
    Conversation {
        id: Uuid::new_v4(), // Will be set by upsert based on source_id + external_id
        source_id: proto.source_id,
        external_id: if proto.external_id.is_empty() {
            None
        } else {
            Some(proto.external_id)
        },
        readable_id: proto.readable_id,
        platform_id: proto.platform_id,
        title: proto.title,
        created_at: ts_from_ms(proto.created_at_ms).unwrap_or_else(Utc::now),
        updated_at: proto.updated_at_ms.and_then(ts_from_ms),
        model: proto.model,
        provider: proto.provider,
        workspace: proto.workspace,
        tokens_in: proto.tokens_in,
        tokens_out: proto.tokens_out,
        cost_usd: proto.cost_usd,
        metadata: if proto.metadata_json.is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            serde_json::from_str(&proto.metadata_json).unwrap_or_default()
        },
        harness: proto.harness,
        version: i64::try_from(proto.version).unwrap_or(i64::MAX),
        message_count: i64::from(proto.message_count),
        parent_conversation_id: proto.parent_conversation_id,
        parent_message_idx: proto.parent_message_idx,
        fork_type: proto.fork_type,
    }
}

/// Convert proto Message to domain model.
pub fn message_from_proto(proto: proto::Message, conversation_id: Uuid) -> Message {
    let sender: Option<Sender> = if proto.sender_json.is_empty() {
        None
    } else {
        serde_json::from_str(&proto.sender_json).ok()
    };

    Message {
        id: Uuid::new_v4(),
        conversation_id,
        idx: proto.idx,
        role: MessageRole::from(proto.role.as_str()),
        content: proto.content,
        parts_json: if proto.parts_json.is_empty() {
            serde_json::json!([])
        } else {
            serde_json::from_str(&proto.parts_json).unwrap_or_else(|_| serde_json::json!([]))
        },
        created_at: proto.created_at_ms.and_then(ts_from_ms),
        model: proto.model,
        tokens: proto.tokens,
        cost_usd: proto.cost_usd,
        metadata: if proto.metadata_json.is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            serde_json::from_str(&proto.metadata_json).unwrap_or_default()
        },
        sender,
        provider: proto.provider,
        harness: proto.harness,
        client_id: proto.client_id,
    }
}

// ============================================================================
// Read Service Conversions
// ============================================================================

pub fn conversation_to_proto(conv: &Conversation) -> proto::Conversation {
    proto::Conversation {
        source_id: conv.source_id.clone(),
        external_id: conv.external_id.clone().unwrap_or_default(),
        title: conv.title.clone(),
        created_at_ms: conv.created_at.timestamp_millis(),
        updated_at_ms: conv.updated_at.map(|dt| dt.timestamp_millis()),
        model: conv.model.clone(),
        provider: conv.provider.clone(),
        workspace: conv.workspace.clone(),
        tokens_in: conv.tokens_in,
        tokens_out: conv.tokens_out,
        cost_usd: conv.cost_usd,
        metadata_json: conv.metadata.to_string(),
        harness: conv.harness.clone(),
        readable_id: conv.readable_id.clone(),
        platform_id: conv.platform_id.clone(),
        version: u64::try_from(conv.version).unwrap_or(0),
        message_count: u32::try_from(conv.message_count).unwrap_or(0),
        parent_conversation_id: conv.parent_conversation_id.clone(),
        parent_message_idx: conv.parent_message_idx,
        fork_type: conv.fork_type.clone(),
    }
}

pub fn message_to_proto(msg: &Message) -> proto::Message {
    proto::Message {
        idx: msg.idx,
        role: msg.role.to_string(),
        content: msg.content.clone(),
        parts_json: msg.parts_json.to_string(),
        created_at_ms: msg.created_at.map(|dt| dt.timestamp_millis()),
        model: msg.model.clone(),
        tokens: msg.tokens,
        cost_usd: msg.cost_usd,
        metadata_json: msg.metadata.to_string(),
        sender_json: msg
            .sender
            .as_ref()
            .map(|s| serde_json::to_string(s).unwrap_or_default())
            .unwrap_or_default(),
        provider: msg.provider.clone(),
        harness: msg.harness.clone(),
        client_id: msg.client_id.clone(),
        id: Some(msg.id.to_string()),
    }
}

pub fn message_event_to_proto(event: &MessageEvent) -> proto::MessageEvent {
    proto::MessageEvent {
        id: event.id.to_string(),
        conversation_id: event.conversation_id.to_string(),
        idx: event.idx,
        payload_json: event.payload_json.clone(),
        created_at_ms: event.created_at.map_or(0, |dt| dt.timestamp_millis()),
        metadata_json: event.metadata.to_string(),
    }
}

pub fn conversation_summary_to_proto(
    conv: &Conversation,
    message_count: i64,
    first_user_message: Option<String>,
) -> proto::ConversationSummary {
    proto::ConversationSummary {
        conversation: Some(conversation_to_proto(conv)),
        message_count,
        first_user_message: first_user_message.unwrap_or_default(),
    }
}
