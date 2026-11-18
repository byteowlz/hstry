//! Background service for watching and syncing sources.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, interval};
use tokio_stream::wrappers::TcpListenerStream;
#[cfg(unix)]
use tokio_stream::wrappers::UnixListenerStream;
use walkdir::WalkDir;

use crate::ServiceCommand;
use crate::adapter_manifest;
use crate::sync;
use hstry_core::config::ServiceTransport;
use hstry_core::models::Source;
use hstry_core::service::{
    MAX_MESSAGE_SIZE, ReadService, ReadServiceServer, SearchService, SearchServiceServer,
    WriteService, WriteServiceServer, conversation_from_proto, conversation_summary_to_proto,
    conversation_to_proto, hit_to_proto, message_event_to_proto, message_from_proto,
    message_to_proto, search_request_to_opts,
};
use hstry_core::{Config, Database};
use hstry_runtime::{AdapterRunner, Runtime};

const DETECT_THRESHOLD: f32 = 0.5;

#[derive(Clone)]
struct ServerState {
    db: Arc<Database>,
}

#[tonic::async_trait]
impl SearchService for ServerState {
    async fn search(
        &self,
        request: tonic::Request<hstry_core::service::proto::SearchRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::SearchResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();
        let opts = search_request_to_opts(&request);
        let query = request.query.clone();

        let caller = opts
            .visibility
            .clone()
            .unwrap_or(hstry_core::privacy::Caller {
                cwd: String::new(),
                session_id: None,
            });
        let report = hstry_core::privacy::with_caller(caller, self.db.search_report(&query, opts))
            .await
            .map_err(|e| tonic::Status::internal(format!("Search failed: {e}")))?;

        let budget = hstry_core::recall::Budget {
            total: if request.max_chars == 0 {
                3000
            } else {
                request.max_chars as usize
            },
            snippet: if request.snippet_chars == 0 {
                300
            } else {
                request.snippet_chars as usize
            },
        };
        let envelope = hstry_core::recall::project(&report, budget, request.raw)
            .map_err(|e| tonic::Status::invalid_argument(e.to_string()))?;
        let response = hstry_core::service::proto::SearchResponse {
            visibility_version: 1,
            hits: if request.raw {
                report.hits.iter().map(hit_to_proto).collect()
            } else {
                Vec::new()
            },
            envelope_json: envelope.to_string(),
        };
        Ok(tonic::Response::new(response))
    }
}

#[tonic::async_trait]
impl WriteService for ServerState {
    async fn write_conversation(
        &self,
        request: tonic::Request<hstry_core::service::proto::WriteConversationRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::WriteConversationResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();
        let Some(conv_proto) = request.conversation else {
            return Err(tonic::Status::invalid_argument("conversation is required"));
        };

        // Convert and upsert conversation
        let conv = conversation_from_proto(conv_proto);
        tracing::debug!(
            external_id = ?conv.external_id,
            platform_id = ?conv.platform_id,
            "write_conversation: about to upsert"
        );
        self.db
            .upsert_conversation(&conv)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to upsert conversation: {e}")))?;

        // Get the actual conversation ID (may differ if it was an update)
        let conv_id = if let Some(ref external_id) = conv.external_id {
            self.db
                .get_conversation_id(&conv.source_id, external_id)
                .await
                .map_err(|e| {
                    tonic::Status::internal(format!("Failed to get conversation ID: {e}"))
                })?
                .unwrap_or(conv.id)
        } else {
            conv.id
        };

        // Insert messages (idempotent: skips duplicates)
        let mut messages_written = 0i32;
        for msg_proto in request.messages {
            let msg = message_from_proto(msg_proto, conv_id);
            let written =
                self.db.insert_message(&msg).await.map_err(|e| {
                    tonic::Status::internal(format!("Failed to insert message: {e}"))
                })?;
            if written {
                messages_written += 1;
            }
        }

        // Fetch current version and message_count
        let (version, message_count) = self
            .db
            .get_conversation_version(conv_id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to get version: {e}")))?
            .unwrap_or((0, 0));

        Ok(tonic::Response::new(
            hstry_core::service::proto::WriteConversationResponse {
                conversation_id: conv_id.to_string(),
                messages_written,
                version: version as u64,
                message_count: message_count as u32,
            },
        ))
    }

    async fn append_messages(
        &self,
        request: tonic::Request<hstry_core::service::proto::AppendMessagesRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::AppendMessagesResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        // Find existing conversation by source_id + external_id
        let conv_id = self
            .db
            .get_conversation_id(&request.source_id, &request.external_id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to find conversation: {e}")))?
            .ok_or_else(|| tonic::Status::not_found("Conversation not found"))?;

        // Insert messages (idempotent: skips duplicates)
        let mut messages_written = 0i32;
        for msg_proto in request.messages {
            let msg = message_from_proto(msg_proto, conv_id);
            let written =
                self.db.insert_message(&msg).await.map_err(|e| {
                    tonic::Status::internal(format!("Failed to insert message: {e}"))
                })?;
            if written {
                messages_written += 1;
            }
        }

        // Update conversation updated_at if provided
        if let Some(updated_at_ms) = request.updated_at_ms
            && let Some(updated_at) = chrono::DateTime::from_timestamp_millis(updated_at_ms)
        {
            let _ = self
                .db
                .update_conversation_updated_at(conv_id, updated_at.with_timezone(&chrono::Utc))
                .await;
        }

        // Fetch current version and message_count
        let (version, message_count) = self
            .db
            .get_conversation_version(conv_id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to get version: {e}")))?
            .unwrap_or((0, 0));

        Ok(tonic::Response::new(
            hstry_core::service::proto::AppendMessagesResponse {
                conversation_id: conv_id.to_string(),
                messages_written,
                version: version as u64,
                message_count: message_count as u32,
            },
        ))
    }

    async fn update_conversation(
        &self,
        request: tonic::Request<hstry_core::service::proto::UpdateConversationRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::UpdateConversationResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        if request.source_id.is_empty() || request.external_id.is_empty() {
            return Err(tonic::Status::invalid_argument(
                "source_id and external_id are required",
            ));
        }

        tracing::debug!(
            source_id = %request.source_id,
            external_id = %request.external_id,
            platform_id = ?request.platform_id,
            "update_conversation: received request"
        );

        let conv_id = self
            .db
            .get_conversation_id(&request.source_id, &request.external_id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to find conversation: {e}")))?
            .ok_or_else(|| tonic::Status::not_found("Conversation not found"))?;

        let metadata_json = request
            .metadata_json
            .as_ref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());

        self.db
            .update_conversation_metadata_full(
                conv_id,
                request.title.as_deref(),
                request.workspace.as_deref(),
                request.model.as_deref(),
                request.provider.as_deref(),
                metadata_json.as_ref(),
                request.readable_id.as_deref(),
                request.harness.as_deref(),
                request.platform_id.as_deref(),
                request.parent_conversation_id.as_deref(),
                request.parent_message_idx,
                request.fork_type.as_deref(),
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to update conversation: {e}")))?;

        Ok(tonic::Response::new(
            hstry_core::service::proto::UpdateConversationResponse {
                conversation_id: conv_id.to_string(),
            },
        ))
    }

    async fn delete_conversation(
        &self,
        request: tonic::Request<hstry_core::service::proto::DeleteConversationRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::DeleteConversationResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        if request.source_id.is_empty() || request.external_id.is_empty() {
            return Err(tonic::Status::invalid_argument(
                "source_id and external_id are required",
            ));
        }

        let conv_id = self
            .db
            .get_conversation_id(&request.source_id, &request.external_id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to find conversation: {e}")))?
            .ok_or_else(|| tonic::Status::not_found("Conversation not found"))?;

        self.db
            .delete_conversation(conv_id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to delete conversation: {e}")))?;

        Ok(tonic::Response::new(
            hstry_core::service::proto::DeleteConversationResponse {
                conversation_id: conv_id.to_string(),
            },
        ))
    }

    async fn upload_attachment(
        &self,
        request: tonic::Request<hstry_core::service::proto::UploadAttachmentRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::UploadAttachmentResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        let attachment_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::parse_str(&request.message_id)
            .map_err(|_| tonic::Status::invalid_argument("Invalid message_id"))?;

        self.db
            .insert_attachment(
                &attachment_id,
                message_id,
                &request.mime_type,
                request.filename.as_deref(),
                &request.data,
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to insert attachment: {e}")))?;

        Ok(tonic::Response::new(
            hstry_core::service::proto::UploadAttachmentResponse { attachment_id },
        ))
    }

    async fn add_tag(
        &self,
        request: tonic::Request<hstry_core::service::proto::AddTagRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::AddTagResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();
        let conv_id = uuid::Uuid::parse_str(&request.conversation_id)
            .map_err(|_| tonic::Status::invalid_argument("Invalid conversation_id"))?;

        let added = self
            .db
            .add_conversation_tag(conv_id, &request.tag)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to add tag: {e}")))?;

        Ok(tonic::Response::new(
            hstry_core::service::proto::AddTagResponse { added },
        ))
    }

    async fn remove_tag(
        &self,
        request: tonic::Request<hstry_core::service::proto::RemoveTagRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::RemoveTagResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();
        let conv_id = uuid::Uuid::parse_str(&request.conversation_id)
            .map_err(|_| tonic::Status::invalid_argument("Invalid conversation_id"))?;

        let removed = self
            .db
            .remove_conversation_tag(conv_id, &request.tag)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to remove tag: {e}")))?;

        Ok(tonic::Response::new(
            hstry_core::service::proto::RemoveTagResponse { removed },
        ))
    }
}

#[tonic::async_trait]
impl ReadService for ServerState {
    async fn get_conversation(
        &self,
        request: tonic::Request<hstry_core::service::proto::GetConversationRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::GetConversationResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        let conv = self
            .db
            .get_conversation_by_reference(
                if request.source_id.is_empty() {
                    None
                } else {
                    Some(request.source_id.as_str())
                },
                if request.external_id.is_empty() {
                    None
                } else {
                    Some(request.external_id.as_str())
                },
                if request.readable_id.is_empty() {
                    None
                } else {
                    Some(request.readable_id.as_str())
                },
                if request.conversation_id.is_empty() {
                    None
                } else {
                    Some(request.conversation_id.as_str())
                },
                if request.workspace.is_empty() {
                    None
                } else {
                    Some(request.workspace.as_str())
                },
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to load conversation: {e}")))?;

        let response = hstry_core::service::proto::GetConversationResponse {
            conversation: conv.as_ref().map(conversation_to_proto),
        };
        Ok(tonic::Response::new(response))
    }

    async fn get_messages(
        &self,
        request: tonic::Request<hstry_core::service::proto::GetMessagesRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::GetMessagesResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        let conv = self
            .db
            .get_conversation_by_reference(
                if request.source_id.is_empty() {
                    None
                } else {
                    Some(request.source_id.as_str())
                },
                if request.external_id.is_empty() {
                    None
                } else {
                    Some(request.external_id.as_str())
                },
                if request.readable_id.is_empty() {
                    None
                } else {
                    Some(request.readable_id.as_str())
                },
                if request.conversation_id.is_empty() {
                    None
                } else {
                    Some(request.conversation_id.as_str())
                },
                if request.workspace.is_empty() {
                    None
                } else {
                    Some(request.workspace.as_str())
                },
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to resolve conversation: {e}")))?;

        let Some(conv) = conv else {
            return Ok(tonic::Response::new(
                hstry_core::service::proto::GetMessagesResponse {
                    conversation_id: String::new(),
                    messages: Vec::new(),
                },
            ));
        };

        let mut messages = self
            .db
            .get_messages_cached(conv.id)
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to load messages: {e}")))?;

        if request.limit > 0 && messages.len() > request.limit as usize {
            let start = messages.len() - request.limit as usize;
            messages = messages.split_off(start);
        }

        let response = hstry_core::service::proto::GetMessagesResponse {
            conversation_id: conv.id.to_string(),
            messages: messages.iter().map(message_to_proto).collect(),
        };
        Ok(tonic::Response::new(response))
    }

    async fn get_message_events(
        &self,
        request: tonic::Request<hstry_core::service::proto::GetMessageEventsRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::GetMessageEventsResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();

        let conv = self
            .db
            .get_conversation_by_reference(
                if request.source_id.is_empty() {
                    None
                } else {
                    Some(request.source_id.as_str())
                },
                if request.external_id.is_empty() {
                    None
                } else {
                    Some(request.external_id.as_str())
                },
                if request.readable_id.is_empty() {
                    None
                } else {
                    Some(request.readable_id.as_str())
                },
                if request.conversation_id.is_empty() {
                    None
                } else {
                    Some(request.conversation_id.as_str())
                },
                if request.workspace.is_empty() {
                    None
                } else {
                    Some(request.workspace.as_str())
                },
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to resolve conversation: {e}")))?;

        let Some(conv) = conv else {
            return Ok(tonic::Response::new(
                hstry_core::service::proto::GetMessageEventsResponse {
                    conversation_id: String::new(),
                    events: Vec::new(),
                },
            ));
        };

        let events = self
            .db
            .get_message_events(
                conv.id,
                if request.after_idx > 0 {
                    Some(request.after_idx)
                } else {
                    None
                },
                if request.after_created_at_ms > 0 {
                    Some(request.after_created_at_ms)
                } else {
                    None
                },
                if request.limit > 0 {
                    Some(request.limit)
                } else {
                    None
                },
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to load events: {e}")))?;

        let response = hstry_core::service::proto::GetMessageEventsResponse {
            conversation_id: conv.id.to_string(),
            events: events.iter().map(message_event_to_proto).collect(),
        };

        Ok(tonic::Response::new(response))
    }

    async fn list_conversations(
        &self,
        request: tonic::Request<hstry_core::service::proto::ListConversationsRequest>,
    ) -> std::result::Result<
        tonic::Response<hstry_core::service::proto::ListConversationsResponse>,
        tonic::Status,
    > {
        let request = request.into_inner();
        let summaries = self
            .db
            .list_conversation_summaries(hstry_core::db::ListConversationsOptions {
                source_id: if request.source_id.is_empty() {
                    None
                } else {
                    Some(request.source_id)
                },
                workspace: if request.workspace.is_empty() {
                    None
                } else {
                    Some(request.workspace)
                },
                after: None,
                before: None,
                limit: if request.limit > 0 {
                    Some(request.limit)
                } else {
                    None
                },
            })
            .await
            .map_err(|e| tonic::Status::internal(format!("Failed to list conversations: {e}")))?;

        let response = hstry_core::service::proto::ListConversationsResponse {
            conversations: summaries
                .iter()
                .map(|summary| {
                    conversation_summary_to_proto(
                        &summary.conversation,
                        summary.message_count,
                        summary.first_user_message.clone(),
                    )
                })
                .collect(),
        };

        Ok(tonic::Response::new(response))
    }
}

pub async fn cmd_service(config_path: &Path, command: ServiceCommand) -> Result<()> {
    match command {
        ServiceCommand::Enable => {
            let mut config = Config::ensure_at(config_path)?;
            config.service.enabled = true;
            config.save_to_path(config_path)?;
            println!("Service enabled in config.");
        }
        ServiceCommand::Disable => {
            let mut config = Config::ensure_at(config_path)?;
            config.service.enabled = false;
            config.save_to_path(config_path)?;
            stop_service()?;
            println!("Service disabled in config.");
        }
        ServiceCommand::Start => {
            start_service(config_path)?;
        }
        ServiceCommand::Run => {
            run_service(config_path).await?;
        }
        ServiceCommand::Restart => {
            stop_service()?;
            start_service(config_path)?;
        }
        ServiceCommand::Stop => {
            stop_service()?;
        }
        ServiceCommand::Status => {
            let status = get_service_status(config_path)?;
            let enabled = if status.enabled {
                "enabled"
            } else {
                "disabled"
            };
            let running = if status.running { "running" } else { "stopped" };
            if let Some(pid) = status.pid {
                println!("Service {enabled}, {running} (pid {pid}).");
            } else {
                println!("Service {enabled}, {running}.");
            }
        }
    }

    Ok(())
}

fn start_service(config_path: &Path) -> Result<()> {
    let config = Config::ensure_at(config_path)?;
    if !config.service.enabled {
        anyhow::bail!("Service is disabled in config. Run `hstry service enable` first.");
    }

    if let Some(pid) = read_pid_file().unwrap_or(None) {
        if is_process_running(pid) {
            anyhow::bail!("Service already running with pid {pid}");
        }
        let _ = std::fs::remove_file(pid_file_path());
    }

    let exe = std::env::current_exe().context("Failed to locate current executable")?;
    let log_file = open_log_file()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--config")
        .arg(config_path)
        .arg("service")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(log_file.try_clone()?)
        .stderr(log_file);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    let child = cmd.spawn().context("Failed to start service process")?;
    let pid = child.id();
    write_pid_file(pid)?;
    println!("Service started (pid {pid}).");
    Ok(())
}

fn stop_service() -> Result<()> {
    let Some(pid) = read_pid_file()? else {
        println!("Service not running.");
        return Ok(());
    };

    if is_process_running(pid) {
        terminate_process(pid)?;
        println!("Sent termination signal to service (pid {pid}).");
    } else {
        println!("Service not running.");
    }

    let _ = std::fs::remove_file(pid_file_path());
    Ok(())
}

#[cfg(unix)]
pub(crate) fn terminate_process(pid: u32) -> Result<()> {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let pid_i32 = i32::try_from(pid).context("Invalid PID")?;
    kill(Pid::from_raw(pid_i32), Signal::SIGTERM).context("Failed to send SIGTERM")
}

#[cfg(windows)]
pub(crate) fn terminate_process(pid: u32) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("Failed to run taskkill")?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("taskkill exited with {status}")
    }
}

#[cfg(unix)]
pub(crate) fn is_process_running(pid: u32) -> bool {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    i32::try_from(pid)
        .map(|pid_i32| kill(Pid::from_raw(pid_i32), None).is_ok())
        .unwrap_or(false)
}

#[cfg(windows)]
pub(crate) fn is_process_running(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .split(',')
                    .nth(1)
                    .is_some_and(|field| field.trim_matches('"').trim() == pid.to_string())
        })
}

pub fn get_service_status(config_path: &Path) -> Result<ServiceStatus> {
    let config = Config::ensure_at(config_path)?;
    let pid = read_pid_file()?;
    let running = pid.is_some_and(is_process_running);
    Ok(ServiceStatus {
        enabled: config.service.enabled,
        running,
        pid: if running { pid } else { None },
    })
}

#[derive(Debug, serde::Serialize)]
pub struct ServiceStatus {
    pub enabled: bool,
    pub running: bool,
    pub pid: Option<u32>,
}

fn service_state_dir() -> PathBuf {
    let state_dir = xdg_state_dir();
    state_dir.join("hstry")
}

/// Get XDG-compliant state directory.
/// Checks `$XDG_STATE_HOME` first, then falls back to `~/.local/state`.
pub(crate) fn xdg_state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    // Fallback: ~/.local/state on Unix, platform default elsewhere
    if cfg!(unix) {
        dirs::home_dir().map_or_else(|| PathBuf::from("."), |h| h.join(".local").join("state"))
    } else {
        dirs::state_dir()
            .unwrap_or_else(|| dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")))
    }
}

fn pid_file_path() -> PathBuf {
    service_state_dir().join("service.pid")
}

fn log_file_path() -> PathBuf {
    service_state_dir().join("service.log")
}

fn open_log_file() -> Result<File> {
    let dir = service_state_dir();
    std::fs::create_dir_all(&dir)?;
    let path = log_file_path();
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    Ok(file)
}

fn read_pid_file() -> Result<Option<u32>> {
    let path = pid_file_path();
    if !path.exists() {
        return Ok(None);
    }
    let contents = std::fs::read_to_string(path)?;
    let pid = contents.trim().parse::<u32>().ok();
    Ok(pid)
}

fn write_pid_file(pid: u32) -> Result<()> {
    let dir = service_state_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(pid_file_path(), pid.to_string())?;
    Ok(())
}

async fn run_service(config_path: &Path) -> Result<()> {
    let mut state = ServiceState::load(config_path).await?;
    let server_handle = if state.config.service.search_api {
        Some(
            start_search_server(
                state.config.service.transport,
                state.config.service.search_port,
                state.db.clone(),
            )
            .await?,
        )
    } else {
        None
    };
    // Set up filesystem watches after the server is accepting connections.
    // notify 8.x watch() with RecursiveMode::Recursive blocks the current
    // thread while it walks the directory tree to register inotify watches,
    // so this must happen after the gRPC server has been spawned.
    state.refresh_watches().await?;

    state.sync_all().await?;

    let safety_poll_secs = state.config.service.poll_interval_secs.max(300);
    let mut tick = interval(Duration::from_secs(safety_poll_secs));

    // Debounce file-watcher events: collect events over a short window before syncing.
    // This prevents a tight loop when watched directories see rapid writes while
    // still keeping sync latency low enough for "fresh" behavior.
    const DEBOUNCE_MS: u64 = 750;
    let mut debounce_deadline: Option<Instant> = None;
    let mut pending_paths: Vec<PathBuf> = Vec::new();

    loop {
        let debounce_sleep = async {
            match debounce_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            _ = tick.tick() => {
                // Clear any pending debounce since we're doing a full sync anyway
                debounce_deadline = None;
                pending_paths.clear();
                state.sync_all().await?;
            }
            Some(event_path) = state.event_rx.recv() => {
                pending_paths.push(event_path);
                // Set (or extend) the debounce window
                if debounce_deadline.is_none() {
                    debounce_deadline = Some(Instant::now() + Duration::from_millis(DEBOUNCE_MS));
                }
            }
            _ = debounce_sleep => {
                // Debounce window expired: process the accumulated events as a single batch
                let paths: Vec<PathBuf> = std::mem::take(&mut pending_paths);
                debounce_deadline = None;
                state.handle_events_batch(paths).await?;
            }
            _ = tokio::signal::ctrl_c() => {
                println!("Service shutting down.");
                break;
            }
        }
    }

    if let Some(handle) = server_handle {
        handle.abort();
    }
    Ok(())
}

async fn start_search_server(
    transport: ServiceTransport,
    port: Option<u16>,
    db: Arc<Database>,
) -> Result<tokio::task::JoinHandle<()>> {
    let server = ServerState { db };

    match transport {
        ServiceTransport::Tcp => start_tcp_server(port, server).await,
        #[cfg(unix)]
        ServiceTransport::Unix => start_unix_server(server).await,
        #[cfg(not(unix))]
        ServiceTransport::Unix => {
            anyhow::bail!("Unix domain sockets are not supported on this platform")
        }
    }
}

async fn start_tcp_server(
    port: Option<u16>,
    server: ServerState,
) -> Result<tokio::task::JoinHandle<()>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port.unwrap_or(0)));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;

    let port_path = hstry_core::paths::service_port_path();
    if let Some(parent) = port_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&port_path, local_addr.port().to_string())?;

    println!("Service listening on {local_addr} (TCP)");

    let handle = tokio::spawn(async move {
        if let Err(err) = tonic::transport::Server::builder()
            .add_service(
                SearchServiceServer::new(server.clone())
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE),
            )
            .add_service(
                WriteServiceServer::new(server.clone())
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE),
            )
            .add_service(
                ReadServiceServer::new(server)
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE),
            )
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
        {
            eprintln!("Service error: {err}");
        }
    });

    Ok(handle)
}

#[cfg(unix)]
async fn start_unix_server(server: ServerState) -> Result<tokio::task::JoinHandle<()>> {
    let socket_path = hstry_core::paths::service_socket_path();

    // Ensure parent directory exists
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Remove stale socket file if it exists
    if socket_path.exists() {
        std::fs::remove_file(&socket_path)?;
    }

    let listener = tokio::net::UnixListener::bind(&socket_path)?;

    // Set socket permissions to user-only (0600)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&socket_path, perms)?;
    }

    println!(
        "Service listening on {} (Unix socket)",
        socket_path.display()
    );

    let handle = tokio::spawn(async move {
        if let Err(err) = tonic::transport::Server::builder()
            .add_service(
                SearchServiceServer::new(server.clone())
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE),
            )
            .add_service(
                WriteServiceServer::new(server.clone())
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE),
            )
            .add_service(
                ReadServiceServer::new(server)
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE),
            )
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await
        {
            eprintln!("Service error: {err}");
        }
    });

    Ok(handle)
}

enum SyncReason {
    Audit,
    Event,
}

enum SourceSyncOutcome {
    Synced,
    SkippedUnchanged,
    Skipped,
}

#[derive(Default, Clone, Copy)]
struct SyncCycleStats {
    sources_synced: usize,
    sources_skipped_unchanged: usize,
}

impl SyncCycleStats {
    fn record(&mut self, outcome: SourceSyncOutcome) {
        match outcome {
            SourceSyncOutcome::Synced => self.sources_synced += 1,
            SourceSyncOutcome::SkippedUnchanged => self.sources_skipped_unchanged += 1,
            SourceSyncOutcome::Skipped => {}
        }
    }
}

struct ServiceState {
    config_path: PathBuf,
    config: Config,
    config_mtime: Option<SystemTime>,
    db: Arc<Database>,
    runner: AdapterRunner,
    enabled_adapters: HashSet<String>,
    auto_sync_by_id: HashMap<String, bool>,
    watcher: RecommendedWatcher,
    event_rx: mpsc::Receiver<PathBuf>,
    last_remote_sync: Instant,
    /// Run expensive workspace discovery infrequently to avoid idle CPU spikes.
    last_workspace_discovery: Instant,
    /// Track when the last event-triggered sync completed to enforce a cooldown.
    last_event_sync: Instant,
    /// Track consecutive failures per source for exponential backoff.
    /// Maps source_id -> (consecutive_failures, next_retry_after).
    source_backoff: HashMap<String, (u32, Instant)>,
    /// Suppress chatty event-driven resyncs when a source repeatedly yields no changes.
    /// Maps source_id -> do_not_sync_before.
    source_quiet_until: HashMap<String, Instant>,
    /// Per-source adaptive scheduling state (trx-z42c.1).
    /// Maps source_id -> (next_due_at, current_interval_secs).
    source_schedule: HashMap<String, (Instant, u64)>,
    /// Bounded concurrency for the sync loop (trx-z42c.7).
    sync_semaphore: Arc<tokio::sync::Semaphore>,
    /// In-process metrics for observability (trx-z42c.8).
    metrics: Arc<tokio::sync::Mutex<ServiceMetrics>>,
    /// Last time message_events compaction ran (trx-jtxf).
    last_events_compaction: Instant,
}

/// Per-process counters surfaced through structured logs (trx-z42c.8).
#[derive(Default, Debug)]
struct ServiceMetrics {
    syncs_total: u64,
    #[allow(dead_code)]
    syncs_skipped: u64,
    syncs_failed: u64,
    events_compacted_total: i64,
    per_source: HashMap<String, SourceMetrics>,
}

#[derive(Default, Debug, Clone)]
struct SourceMetrics {
    syncs: u64,
    failures: u64,
    last_duration_ms: u64,
    last_synced_at: Option<chrono::DateTime<chrono::Utc>>,
    cumulative_conversations: usize,
    cumulative_messages: usize,
}

impl ServiceState {
    async fn load(config_path: &Path) -> Result<Self> {
        let config = Config::ensure_at(config_path)?;
        let config_mtime = config_path.metadata().and_then(|m| m.modified()).ok();

        let db = Arc::new(Database::open(&config.database).await?);
        crate::apply_storage_config(&db, &config);
        let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
            anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
        })?;
        adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;
        let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());

        let enabled_adapters = enabled_adapters(&config, &runner);
        let auto_sync_by_id = auto_sync_map(&config);

        let (event_tx, event_rx) = mpsc::channel(64);
        let watcher = build_watcher(event_tx)?;

        let max_concurrent = config.service.resources.max_concurrent_syncs.max(1);
        let sync_semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrent));

        let state = Self {
            config_path: config_path.to_path_buf(),
            config,
            config_mtime,
            db,
            runner,
            enabled_adapters,
            auto_sync_by_id,
            watcher,
            event_rx,
            last_remote_sync: Instant::now(),
            last_workspace_discovery: Instant::now() - Duration::from_secs(3600),
            last_event_sync: Instant::now() - Duration::from_secs(300), // allow immediate first sync
            source_backoff: HashMap::new(),
            source_quiet_until: HashMap::new(),
            source_schedule: HashMap::new(),
            sync_semaphore,
            metrics: Arc::new(tokio::sync::Mutex::new(ServiceMetrics::default())),
            last_events_compaction: Instant::now() - Duration::from_secs(86_400),
        };

        // NOTE: refresh_watches() is called separately by the caller after
        // the search server has been started.  notify 8.x watch() with
        // RecursiveMode::Recursive blocks the current thread while it walks
        // the directory tree, which would delay gRPC server startup.

        Ok(state)
    }

    async fn reload_config_if_needed(&mut self) -> Result<bool> {
        let mtime = self.config_path.metadata().and_then(|m| m.modified()).ok();
        if mtime == self.config_mtime {
            return Ok(false);
        }

        let config = Config::load_from_path(&self.config_path)?;
        let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
            anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
        })?;
        adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;

        let db = Arc::new(Database::open(&config.database).await?);
        crate::apply_storage_config(&db, &config);
        let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());

        self.config = config;
        self.config_mtime = mtime;
        self.db = db;
        self.runner = runner;
        self.enabled_adapters = enabled_adapters(&self.config, &self.runner);
        self.auto_sync_by_id = auto_sync_map(&self.config);

        self.refresh_watches().await?;

        Ok(true)
    }

    async fn refresh_watches(&mut self) -> Result<()> {
        let sources = self.db.list_sources().await?;
        let watch_paths = collect_watch_paths(
            &self.config,
            &self.runner,
            &self.enabled_adapters,
            &sources,
            &self.config_path,
        )
        .await;

        self.watcher.unwatch(&self.config_path).ok();
        for path in &watch_paths {
            let _ = self.watcher.unwatch(path);
        }

        // notify 8.x `watch()` with RecursiveMode::Recursive performs a
        // synchronous directory walk to register inotify watches. On large
        // directory trees this can block for tens of seconds. Run the
        // registration on a blocking thread so we don't stall the async
        // runtime (and the gRPC server startup that follows).
        let watcher = &mut self.watcher;
        for path in watch_paths {
            let mode = if path.is_dir() {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            if let Err(err) = watcher.watch(&path, mode) {
                tracing::warn!("Failed to watch {}: {err}", path.display());
            }
        }

        Ok(())
    }

    /// Process a batch of file-watcher events efficiently.
    ///
    /// Only syncs sources whose paths overlap with the changed files, avoiding
    /// a full sync of all sources on every file change. Also enforces a minimum
    /// cooldown between event-triggered syncs to prevent tight loops when a
    /// source writes continuously (e.g., an active coding session).
    async fn handle_events_batch(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        // Enforce a minimum cooldown between event-triggered syncs.
        // The poll-interval tick handles full periodic syncs; event batches
        // should only provide faster feedback for changed sources.
        const EVENT_SYNC_COOLDOWN_SECS: u64 = 2;
        if self.last_event_sync.elapsed() < Duration::from_secs(EVENT_SYNC_COOLDOWN_SECS) {
            return Ok(());
        }

        let _ = self.reload_config_if_needed().await?;
        // Deduplicate paths
        let unique_paths: HashSet<PathBuf> = paths.into_iter().collect();
        for path in &unique_paths {
            if should_attempt_discovery(path) {
                self.discover_from_path(path).await?;
            }
        }
        let stats = self.sync_sources_for_paths(&unique_paths).await?;
        self.sync_remotes_if_due().await?;
        println!(
            "sync_cycle reason=event sources_synced={} sources_skipped_unchanged={}",
            stats.sources_synced, stats.sources_skipped_unchanged
        );
        self.last_event_sync = Instant::now();
        Ok(())
    }

    async fn sync_all(&mut self) -> Result<()> {
        let _ = self.reload_config_if_needed().await?;
        self.ensure_config_sources().await?;
        self.discover_default_sources().await?;
        self.maybe_discover_workspaces().await?;
        let stats = self.sync_existing_sources().await?;
        self.sync_remotes_if_due().await?;
        self.maybe_compact_message_events().await?;
        let outbox_depth = self.db.indexer_outbox_depth().await.unwrap_or(0);
        let metrics = self.metrics.lock().await;
        tracing::info!(
            target: "hstry::sync",
            reason = "audit",
            sources_synced = stats.sources_synced,
            sources_skipped_unchanged = stats.sources_skipped_unchanged,
            outbox_depth = outbox_depth,
            syncs_total = metrics.syncs_total,
            syncs_failed = metrics.syncs_failed,
            "sync_cycle"
        );
        println!(
            "sync_cycle reason=audit sources_synced={} sources_skipped_unchanged={} outbox_depth={}",
            stats.sources_synced, stats.sources_skipped_unchanged, outbox_depth
        );
        Ok(())
    }

    /// Run the message_events compaction at most once per
    /// `compaction_interval_secs` (trx-jtxf).
    async fn maybe_compact_message_events(&mut self) -> Result<()> {
        if !self.config.storage.message_events.enabled
            && self.db.count_message_events().await.unwrap_or(0) == 0
        {
            return Ok(());
        }
        let interval_secs = self
            .config
            .storage
            .message_events
            .compaction_interval_secs
            .max(60);
        if self.last_events_compaction.elapsed() < Duration::from_secs(interval_secs) {
            return Ok(());
        }
        self.last_events_compaction = Instant::now();
        let removed = self
            .db
            .compact_message_events(
                self.config.storage.message_events.max_age_days,
                self.config.storage.message_events.max_per_conversation,
            )
            .await?;
        if removed > 0 {
            let mut metrics = self.metrics.lock().await;
            metrics.events_compacted_total += removed;
            tracing::info!(
                target: "hstry::storage",
                rows_removed = removed,
                "compacted_message_events"
            );
        }
        Ok(())
    }

    async fn sync_remotes_if_due(&mut self) -> Result<()> {
        if !self.config.sync.auto_sync {
            return Ok(());
        }
        if self.config.remotes.is_empty() {
            return Ok(());
        }

        let interval_secs = self.config.sync.auto_sync_interval_secs.max(30);
        if self.last_remote_sync.elapsed() < Duration::from_secs(interval_secs) {
            return Ok(());
        }
        self.last_remote_sync = Instant::now();

        let direction = match self.config.sync.mode {
            hstry_core::config::SyncMode::Hub => hstry_core::remote::SyncDirection::Pull,
            hstry_core::config::SyncMode::Satellite => hstry_core::remote::SyncDirection::Push,
            hstry_core::config::SyncMode::Standalone => return Ok(()),
        };

        let remotes: Vec<_> = if let Some(ref name) = self.config.sync.hub_remote {
            self.config
                .remotes
                .iter()
                .filter(|r| r.enabled && &r.name == name)
                .collect()
        } else {
            self.config.remotes.iter().filter(|r| r.enabled).collect()
        };

        for remote_config in remotes {
            let _ = match direction {
                hstry_core::remote::SyncDirection::Pull => {
                    hstry_core::remote::sync_from_remote(&self.db, remote_config)
                        .await
                        .map(|_| ())
                }
                hstry_core::remote::SyncDirection::Push => {
                    let device_namespace = self.config.sync.device_namespace()?;
                    hstry_core::remote::sync_to_remote(
                        &self.config.database,
                        remote_config,
                        &device_namespace,
                    )
                    .await
                    .map(|_| ())
                }
                hstry_core::remote::SyncDirection::Bidirectional => Ok(()),
            };
        }

        Ok(())
    }

    async fn ensure_config_sources(&self) -> Result<()> {
        // trx-gzfh: validate config-driven sources against the
        // invariant. A bad config row is a hard error; the service
        // refuses to register it rather than silently creating a
        // spurious source.
        let canonical_roots = resolve_canonical_roots(&self.runner).await;
        for source in &self.config.sources {
            let existing = self.db.get_source(&source.id).await?;
            let others: Vec<Source> = self
                .db
                .list_sources()
                .await?
                .into_iter()
                .filter(|s| s.id != source.id)
                .collect();

            let entry = match existing {
                Some(mut entry) => {
                    let adapter_changed = entry.adapter != source.adapter;
                    let path_changed =
                        entry.path.as_deref().map(str::trim).unwrap_or("") != source.path.trim();
                    if adapter_changed || path_changed {
                        let validated = hstry_core::source_registry::validate_new_source(
                            &source.adapter,
                            &source.path,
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
                    }
                    entry
                }
                None => hstry_core::source_registry::validate_new_source(
                    &source.adapter,
                    &source.path,
                    source.id.clone(),
                    serde_json::Value::Object(serde_json::Map::default()),
                    &canonical_roots,
                    &others,
                    |p| p.is_dir(),
                )
                .map_err(|e| {
                    anyhow::anyhow!("config source '{id}' rejected: {e}", id = source.id)
                })?,
            };
            self.db.upsert_source(&entry).await?;
        }
        Ok(())
    }

    async fn discover_default_sources(&self) -> Result<()> {
        for adapter_name in self.runner.list_adapters() {
            if !self.enabled_adapters.contains(&adapter_name) {
                continue;
            }

            let Some(adapter_path) = self.runner.find_adapter(&adapter_name) else {
                continue;
            };
            let Ok(info) = self.runner.get_info(&adapter_path).await else {
                continue;
            };

            for default_path in &info.default_paths {
                let expanded = Config::expand_path(default_path);
                if !expanded.exists() {
                    continue;
                }
                self.detect_and_upsert(&adapter_name, &adapter_path, &expanded)
                    .await?;
            }
        }
        Ok(())
    }

    async fn maybe_discover_workspaces(&mut self) -> Result<()> {
        const WORKSPACE_DISCOVERY_INTERVAL_SECS: u64 = 3600;
        if self.last_workspace_discovery.elapsed()
            < Duration::from_secs(WORKSPACE_DISCOVERY_INTERVAL_SECS)
        {
            return Ok(());
        }
        self.last_workspace_discovery = Instant::now();
        self.discover_workspaces().await
    }

    async fn discover_workspaces(&self) -> Result<()> {
        for root in &self.config.workspaces {
            let root = Config::expand_path(root);
            if !root.exists() {
                continue;
            }
            self.discover_workspace_root(&root).await?;
        }
        Ok(())
    }

    async fn discover_workspace_root(&self, root: &Path) -> Result<()> {
        self.discover_from_path(root).await?;

        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| !should_skip(entry))
        {
            let Ok(entry) = entry else {
                continue;
            };

            let path = entry.path();
            if entry.file_type().is_dir() {
                if is_candidate_dir(path) {
                    self.discover_from_path(path).await?;
                }
            } else if is_candidate_file(path) {
                self.discover_from_path(path).await?;
            }
        }

        Ok(())
    }

    async fn discover_from_path(&self, path: &Path) -> Result<()> {
        let path = path.to_path_buf();
        let path_str = path.to_string_lossy().to_string();

        let mut best_adapter = None;
        let mut best_confidence = 0.0f32;

        for adapter_name in self.runner.list_adapters() {
            if !self.enabled_adapters.contains(&adapter_name) {
                continue;
            }
            let Some(adapter_path) = self.runner.find_adapter(&adapter_name) else {
                continue;
            };
            let confidence = self
                .runner
                .detect(&adapter_path, &path_str)
                .await
                .ok()
                .flatten()
                .unwrap_or(0.0);
            if confidence > best_confidence {
                best_confidence = confidence;
                best_adapter = Some((adapter_name, adapter_path));
            }
        }

        if let Some((adapter_name, adapter_path)) = best_adapter
            && best_confidence >= DETECT_THRESHOLD
        {
            self.detect_and_upsert(&adapter_name, &adapter_path, &path)
                .await?;
        }

        Ok(())
    }

    async fn detect_and_upsert(
        &self,
        adapter_name: &str,
        adapter_path: &Path,
        path: &Path,
    ) -> Result<()> {
        let path_str = path.to_string_lossy().to_string();
        let confidence = self
            .runner
            .detect(adapter_path, &path_str)
            .await?
            .unwrap_or(0.0);

        if confidence < DETECT_THRESHOLD {
            return Ok(());
        }

        // trx-gzfh: route auto-discovery through the source-registration
        // chokepoint. The validator silently no-ops for inputs that are
        // already-registered or sub-paths of existing sources (the common
        // case during a workspace walk). Other invariant violations are
        // logged and skipped — discovery must never produce a spurious
        // source row.
        let uuid = uuid::Uuid::new_v4().to_string();
        let short = uuid.split('-').next().unwrap_or(uuid.as_str());
        let source_id = format!("{adapter_name}-{short}");

        let canonical_roots = resolve_canonical_roots(&self.runner).await;
        let existing_sources = self.db.list_sources().await?;

        // Skip silently if path is already registered or covered by an
        // existing source — discovery is supposed to be idempotent.
        if existing_sources.iter().any(|s| {
            let same_adapter = s.adapter == adapter_name;
            let path_matches = s
                .path
                .as_deref()
                .map(|p| {
                    let normalized = p.trim_end_matches('/');
                    let candidate = path_str.trim_end_matches('/');
                    let candidate_p = std::path::Path::new(candidate);
                    let existing_p = std::path::Path::new(normalized);
                    candidate == normalized || candidate_p.starts_with(existing_p)
                })
                .unwrap_or(false);
            same_adapter && path_matches
        }) {
            return Ok(());
        }

        let source = match hstry_core::source_registry::validate_new_source(
            adapter_name,
            &path_str,
            source_id.clone(),
            serde_json::Value::Object(serde_json::Map::default()),
            &canonical_roots,
            &existing_sources,
            |p| p.is_dir(),
        ) {
            Ok(s) => s,
            Err(e) => {
                // Discovery is best-effort; refuse silently except on
                // first hit so we don't flood logs during a workspace
                // walk. Concrete categories that matter here:
                //   - cross-harness territory: the file genuinely belongs
                //     to a different adapter's source.
                //   - sub-path of existing source: already handled above
                //     but kept as a defense-in-depth net.
                //   - not-a-directory: discovery handed us a file path,
                //     which is fine to ignore.
                tracing::debug!(
                    "discovery skipped path '{path_str}' for adapter '{adapter_name}': {e}"
                );
                return Ok(());
            }
        };
        self.db.upsert_source(&source).await?;
        println!("Discovered source: {source_id} ({adapter_name})");
        Ok(())
    }

    fn source_fingerprint(path: &Path) -> Option<String> {
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }

        let modified = metadata.modified().ok()?;
        let modified_ns = modified
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_nanos())?;

        Some(format!(
            "{}:{modified_ns}:{}",
            path.display(),
            metadata.len()
        ))
    }

    fn cached_source_fingerprint(source: &Source) -> Option<String> {
        source
            .config
            .get("file_fingerprint")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    async fn persist_source_fingerprint(&self, source: &Source, fingerprint: &str) -> Result<()> {
        let Some(mut updated) = self.db.get_source(&source.id).await? else {
            return Ok(());
        };

        let mut config = match updated.config {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::default(),
        };
        config.insert(
            "file_fingerprint".to_string(),
            serde_json::Value::String(fingerprint.to_string()),
        );
        updated.config = serde_json::Value::Object(config);
        self.db.upsert_source(&updated).await?;
        Ok(())
    }

    async fn sync_one_source(
        &mut self,
        source: &Source,
        now: Instant,
        reason: SyncReason,
    ) -> Result<SourceSyncOutcome> {
        if !self.enabled_adapters.contains(&source.adapter) {
            return Ok(SourceSyncOutcome::Skipped);
        }
        if let Some(auto_sync) = self.auto_sync_by_id.get(&source.id)
            && !auto_sync
        {
            return Ok(SourceSyncOutcome::Skipped);
        }

        let source_path = match source.path.as_ref() {
            Some(path) => Config::expand_path(path),
            None => return Ok(SourceSyncOutcome::Skipped),
        };
        if !source_path.exists() {
            return Ok(SourceSyncOutcome::Skipped);
        }

        // Per-source adaptive scheduling (trx-z42c.1): replaces the legacy
        // hardcoded 30-minute audit floor. Idle sources back off to
        // `max_interval_secs`; active sources fire at `min_interval_secs`.
        if matches!(reason, SyncReason::Audit)
            && let Some((next_due, _)) = self.source_schedule.get(&source.id)
            && now < *next_due
        {
            return Ok(SourceSyncOutcome::Skipped);
        }

        if let Some((failures, retry_after)) = self.source_backoff.get(&source.id)
            && now < *retry_after
        {
            if *failures == 1 {
                println!(
                    "Skipping {id} ({adapter}): backing off after failure",
                    id = source.id,
                    adapter = source.adapter
                );
            }
            return Ok(SourceSyncOutcome::Skipped);
        }

        if matches!(reason, SyncReason::Event)
            && let Some(quiet_until) = self.source_quiet_until.get(&source.id)
            && now < *quiet_until
        {
            return Ok(SourceSyncOutcome::Skipped);
        }

        let current_fingerprint = Self::source_fingerprint(&source_path);
        let cached_fingerprint = Self::cached_source_fingerprint(source);
        if current_fingerprint.is_some() && current_fingerprint == cached_fingerprint {
            return Ok(SourceSyncOutcome::SkippedUnchanged);
        }

        // Acquire concurrency permit (trx-z42c.7).
        let _permit = self.sync_semaphore.clone().acquire_owned().await.ok();

        let started = Instant::now();
        // Optional per-source time budget (trx-z42c.7). 0 disables.
        let budget_ms = self.config.service.resources.per_source_time_budget_ms;
        tracing::info!(
            target: "hstry::sync",
            source = %source.id,
            adapter = %source.adapter,
            reason = ?match reason { SyncReason::Audit => "audit", SyncReason::Event => "event" },
            "sync_source_start"
        );
        println!(
            "Syncing {id} ({adapter})...",
            id = source.id,
            adapter = source.adapter
        );
        let sync_fut = sync::sync_source(&self.db, &self.runner, source);
        let outcome_result = if budget_ms > 0 {
            match tokio::time::timeout(Duration::from_millis(budget_ms), sync_fut).await {
                Ok(res) => res,
                Err(_) => Err(anyhow::anyhow!("sync exceeded {budget_ms}ms time budget")),
            }
        } else {
            sync_fut.await
        };
        match outcome_result {
            Ok(result) => {
                self.source_backoff.remove(&source.id);
                // Adaptive cadence: tighten on activity, back off on idle.
                let scheduler = &self.config.service.scheduler;
                let prev_interval = self
                    .source_schedule
                    .get(&source.id)
                    .map(|(_, i)| *i)
                    .unwrap_or(scheduler.min_interval_secs);
                let next_interval = if result.conversations == 0 && result.messages == 0 {
                    let scaled = (prev_interval as f32 * scheduler.idle_backoff) as u64;
                    scaled.clamp(scheduler.min_interval_secs, scheduler.max_interval_secs)
                } else {
                    scheduler.min_interval_secs
                };
                self.source_schedule.insert(
                    source.id.clone(),
                    (
                        Instant::now() + Duration::from_secs(next_interval),
                        next_interval,
                    ),
                );
                {
                    let mut metrics = self.metrics.lock().await;
                    metrics.syncs_total += 1;
                    let entry = metrics.per_source.entry(source.id.clone()).or_default();
                    entry.syncs += 1;
                    entry.last_duration_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                    entry.last_synced_at = Some(chrono::Utc::now());
                    entry.cumulative_conversations += result.conversations;
                    entry.cumulative_messages += result.messages;
                }
                tracing::info!(
                    target: "hstry::sync",
                    source = %source.id,
                    duration_ms = started.elapsed().as_millis() as u64,
                    new_conversations = result.conversations,
                    new_messages = result.messages,
                    next_interval_secs = next_interval,
                    "sync_source_done"
                );
                if matches!(reason, SyncReason::Event) {
                    if result.conversations == 0 && result.messages == 0 {
                        self.source_quiet_until
                            .insert(source.id.clone(), now + Duration::from_secs(30));
                    } else {
                        self.source_quiet_until.remove(&source.id);
                    }
                }
                if result.conversations > 0 {
                    println!(
                        "  Synced {count} conversations",
                        count = result.conversations
                    );
                } else {
                    println!("  No new conversations");
                }
                if let Some(fingerprint) = current_fingerprint {
                    self.persist_source_fingerprint(source, &fingerprint)
                        .await?;
                }
                Ok(SourceSyncOutcome::Synced)
            }
            Err(err) => {
                {
                    let mut metrics = self.metrics.lock().await;
                    metrics.syncs_failed += 1;
                    let entry = metrics.per_source.entry(source.id.clone()).or_default();
                    entry.failures += 1;
                }
                tracing::warn!(
                    target: "hstry::sync",
                    source = %source.id,
                    error = %err,
                    "sync_source_error"
                );
                eprintln!("  Error: {err}");
                let (prev_failures, _) = self
                    .source_backoff
                    .get(&source.id)
                    .copied()
                    .unwrap_or((0, now));
                let failures = prev_failures + 1;
                let backoff_secs =
                    (30u64 * 2u64.saturating_pow(failures.saturating_sub(1))).min(300);
                let retry_after = now + Duration::from_secs(backoff_secs);
                self.source_backoff
                    .insert(source.id.clone(), (failures, retry_after));
                eprintln!("  Will retry in {backoff_secs}s (failure #{failures})",);
                Ok(SourceSyncOutcome::Skipped)
            }
        }
    }

    async fn sync_existing_sources(&mut self) -> Result<SyncCycleStats> {
        let sources = self.db.list_sources().await?;
        let now = Instant::now();
        let mut stats = SyncCycleStats::default();

        for source in &sources {
            let outcome = self.sync_one_source(source, now, SyncReason::Audit).await?;
            stats.record(outcome);
        }

        Ok(stats)
    }

    /// Sync only sources whose path overlaps with the given set of changed paths.
    ///
    /// A source is considered affected if any changed path starts with (is under)
    /// the source's configured path, or vice versa.
    async fn sync_sources_for_paths(
        &mut self,
        changed_paths: &HashSet<PathBuf>,
    ) -> Result<SyncCycleStats> {
        let sources = self.db.list_sources().await?;
        let now = Instant::now();

        // Canonicalize changed paths for reliable prefix matching
        let canonical_changed: Vec<PathBuf> = changed_paths
            .iter()
            .filter_map(|p| p.canonicalize().ok().or_else(|| Some(p.clone())))
            .collect();

        let mut stats = SyncCycleStats::default();

        for source in &sources {
            let source_path = match &source.path {
                Some(p) => {
                    let expanded = Config::expand_path(p);
                    expanded.canonicalize().unwrap_or(expanded)
                }
                None => continue,
            };

            let affected = canonical_changed.iter().any(|changed| {
                changed.starts_with(&source_path) || source_path.starts_with(changed)
            });
            if !affected {
                continue;
            }

            let outcome = self.sync_one_source(source, now, SyncReason::Event).await?;
            stats.record(outcome);
        }

        Ok(stats)
    }
}

fn build_watcher(event_tx: mpsc::Sender<PathBuf>) -> Result<RecommendedWatcher> {
    let watcher = RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res
                && let Some(path) = event.paths.first()
            {
                let _ = event_tx.blocking_send(path.clone());
            }
        },
        notify::Config::default(),
    )?;
    Ok(watcher)
}

async fn collect_watch_paths(
    _config: &Config,
    runner: &AdapterRunner,
    enabled_adapters: &HashSet<String>,
    sources: &[Source],
    config_path: &Path,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    paths.push(config_path.to_path_buf());

    for adapter_name in runner.list_adapters() {
        if !enabled_adapters.contains(&adapter_name) {
            continue;
        }
        if let Some(adapter_path) = runner.find_adapter(&adapter_name)
            && let Ok(info) = runner.get_info(&adapter_path).await
        {
            for default_path in &info.default_paths {
                let expanded = Config::expand_path(default_path);
                if expanded.exists() {
                    paths.push(expanded);
                }
            }
        }
    }

    for source in sources {
        if let Some(path) = &source.path {
            let expanded = Config::expand_path(path);
            if expanded.exists() {
                paths.push(expanded);
            }
        }
    }

    paths
}

/// Resolve canonical roots for every available adapter. Used by the
/// source-registration chokepoint (trx-gzfh) during workspace discovery
/// to enforce the cross-harness territory rule.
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
                let path = Config::expand_path(p);
                PathBuf::from(path.to_string_lossy().trim_end_matches('/').to_string())
            })
            .collect();
        roots.insert(adapter_name, expanded);
    }
    roots
}

fn enabled_adapters(config: &Config, runner: &AdapterRunner) -> HashSet<String> {
    let mut enabled = HashSet::new();
    for adapter in runner.list_adapters() {
        if config.adapter_enabled(&adapter) {
            enabled.insert(adapter);
        }
    }
    enabled
}

fn auto_sync_map(config: &Config) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    for source in &config.sources {
        map.insert(source.id.clone(), source.auto_sync);
    }
    map
}

fn should_skip(entry: &walkdir::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    matches!(
        name.as_ref(),
        ".git" | ".hg" | ".svn" | "node_modules" | "target" | "dist" | "build" | ".cache"
    )
}

fn should_attempt_discovery(path: &Path) -> bool {
    if path.is_dir() {
        return is_candidate_dir(path);
    }
    if is_candidate_file(path) {
        return true;
    }
    path.parent().is_some_and(is_candidate_dir)
}

fn is_candidate_dir(path: &Path) -> bool {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let name = name.to_lowercase();
    name.contains("claude")
        || name.contains("codex")
        || name.contains("gemini")
        || name.contains("opencode")
        || name.contains("aider")
        || name.contains("cursor")
        || name.contains("chatgpt")
        || name.contains("assistant")
}

fn is_candidate_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("json" | "jsonl")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn search_service_defaults_to_bounded_evidence_not_raw_content() -> anyhow::Result<()> {
        use hstry_core::service::proto;
        let dir = tempfile::tempdir()?;
        let db = Arc::new(Database::open(&dir.path().join("service.db")).await?);
        db.upsert_source(&hstry_core::models::Source {
            id: "test".into(),
            adapter: "pi".into(),
            path: None,
            last_sync_at: None,
            config: serde_json::json!({}),
        })
        .await?;
        let conv = serde_json::from_value(
            serde_json::json!({"externalId":"test","createdAt":1767225600000_i64,"messages":[{"role":"tool","content":format!("{}needle@example.test", "noise ".repeat(1000))}]}),
        )?;
        hstry_core::ingest::ingest_batch(&db, "test", vec![conv]).await?;
        let server = ServerState { db };
        let request = proto::SearchRequest {
            query: "needle@example.test".into(),
            mode: proto::SearchMode::Exact as i32,
            ..Default::default()
        };
        let response = server
            .search(tonic::Request::new(request.clone()))
            .await?
            .into_inner();
        assert!(response.hits.is_empty());
        assert!(response.envelope_json.chars().count() <= 3000);
        let body: serde_json::Value = serde_json::from_str(&response.envelope_json)?;
        assert_eq!(body["result"]["hits"][0]["role"], "tool");
        let response = server
            .search(tonic::Request::new(proto::SearchRequest {
                raw: true,
                ..request
            }))
            .await?
            .into_inner();
        assert!(response.hits[0].content.len() > 5000);
        Ok(())
    }

    #[tokio::test]
    async fn search_service_scopes_privacy_to_request_not_daemon_or_workspace_filter()
    -> anyhow::Result<()> {
        use hstry_core::service::proto;
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(repo.join(".git"))?;
        std::fs::create_dir(&outside)?;
        std::fs::write(repo.join(".pi-private"), "")?;
        let db = Arc::new(Database::open(&dir.path().join("privacy.db")).await?);
        db.upsert_source(&hstry_core::models::Source {
            id: "test".into(),
            adapter: "pi".into(),
            path: None,
            last_sync_at: None,
            config: serde_json::json!({}),
        })
        .await?;
        let conv = serde_json::from_value(
            serde_json::json!({"externalId":"service-private","workspace":repo,"createdAt":1767225600000_i64,"messages":[{"role":"user","content":"needleprivacy"}]}),
        )?;
        hstry_core::ingest::ingest_batch(&db, "test", vec![conv]).await?;
        let server = ServerState { db };
        let base = proto::SearchRequest {
            query: "needleprivacy".into(),
            mode: proto::SearchMode::Exact as i32,
            raw: true,
            workspace: repo.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let outsider = server
            .search(tonic::Request::new(proto::SearchRequest {
                caller_cwd: outside.to_string_lossy().into_owned(),
                ..base.clone()
            }))
            .await?
            .into_inner();
        assert_eq!((outsider.visibility_version, outsider.hits.len()), (1, 0));
        let own = server
            .search(tonic::Request::new(proto::SearchRequest {
                caller_cwd: repo.to_string_lossy().into_owned(),
                ..base.clone()
            }))
            .await?
            .into_inner();
        assert_eq!((own.visibility_version, own.hits.len()), (1, 1));
        let unscoped = hstry_core::privacy::with_caller(
            hstry_core::privacy::Caller {
                cwd: repo.to_string_lossy().into_owned(),
                session_id: None,
            },
            server.search(tonic::Request::new(base)),
        )
        .await?
        .into_inner();
        assert_eq!(unscoped.hits.len(), 0);
        Ok(())
    }

    fn with_temp_env<F: FnOnce()>(f: F) {
        let temp_dir = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
        let state_home = temp_dir.path().join("state");
        let config_home = temp_dir.path().join("config");
        std::fs::create_dir_all(&state_home).unwrap_or_else(|err| panic!("state dir: {err}"));
        std::fs::create_dir_all(&config_home).unwrap_or_else(|err| panic!("config dir: {err}"));

        temp_env::with_vars(
            [
                (
                    "XDG_STATE_HOME",
                    Some(state_home.to_string_lossy().as_ref()),
                ),
                (
                    "XDG_CONFIG_HOME",
                    Some(config_home.to_string_lossy().as_ref()),
                ),
            ],
            f,
        );
    }

    #[test]
    fn status_reports_stopped_when_no_pid_file() {
        with_temp_env(|| {
            let config_path = Config::default_config_path();
            let mut config =
                Config::ensure_at(&config_path).unwrap_or_else(|err| panic!("config: {err}"));
            config.service.enabled = true;
            config
                .save_to_path(&config_path)
                .unwrap_or_else(|err| panic!("save: {err}"));

            let status =
                get_service_status(&config_path).unwrap_or_else(|err| panic!("status: {err}"));
            assert!(status.enabled);
            assert!(!status.running);
            assert!(status.pid.is_none());
        });
    }

    #[test]
    fn status_reports_running_when_pid_alive() {
        with_temp_env(|| {
            let config_path = Config::default_config_path();
            let mut config =
                Config::ensure_at(&config_path).unwrap_or_else(|err| panic!("config: {err}"));
            config.service.enabled = true;
            config
                .save_to_path(&config_path)
                .unwrap_or_else(|err| panic!("save: {err}"));

            let pid = std::process::id();
            std::fs::create_dir_all(service_state_dir())
                .unwrap_or_else(|err| panic!("state dir: {err}"));
            std::fs::write(pid_file_path(), pid.to_string())
                .unwrap_or_else(|err| panic!("pid: {err}"));

            let status =
                get_service_status(&config_path).unwrap_or_else(|err| panic!("status: {err}"));
            assert!(status.enabled);
            assert!(status.running);
            assert_eq!(status.pid, Some(pid));
        });
    }
}
