//! Cooperative local search visibility, not an OS security boundary.
use crate::{Database, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::{
    future::Future,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Caller {
    pub cwd: String,
    pub session_id: Option<String>,
}
tokio::task_local! { static CALLER: Caller; }
impl Caller {
    /// CLI context is distinct from search's workspace/source filters.
    pub fn from_process() -> Self {
        Self {
            cwd: std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            session_id: std::env::var("PI_PRIVATE_SESSION_ID")
                .ok()
                .filter(|s| !s.is_empty()),
        }
    }
}
pub fn current_caller() -> Option<Caller> {
    CALLER.try_with(Clone::clone).ok()
}
pub async fn with_caller<T>(caller: Caller, future: impl Future<Output = T>) -> T {
    CALLER.scope(caller, future).await
}
fn present(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}
pub fn repo_root(cwd: &Path) -> PathBuf {
    let start = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut marked = None;
    for dir in start.ancestors() {
        if marked.is_none() && present(&dir.join(".pi-private")) {
            marked = Some(dir.to_path_buf());
        }
        if present(&dir.join(".git")) {
            return dir.to_path_buf();
        }
    }
    marked.unwrap_or(start)
}
pub fn session_flag_path(id: &str) -> PathBuf {
    let root = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/state"));
    root.join("byteowlz/pi-private/session-visibility")
        .join(format!("{:x}.json", Sha256::digest(id.as_bytes())))
}
fn explicit_private(id: &str) -> Option<bool> {
    let file = session_flag_path(id);
    if !present(&file) {
        return None;
    }
    let state = (|| {
        let meta = std::fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > 4096 {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o022 != 0 {
                return None;
            }
        }
        let raw = std::fs::read(&file).ok()?;
        let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
        if v.get("version")?.as_u64() != Some(1) {
            return None;
        }
        v.get("private")?.as_bool()
    })();
    Some(state.unwrap_or(true))
}
fn header(path: &Path) -> Option<serde_json::Value> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut first = String::new();
    BufReader::new(std::fs::File::open(path).ok()?.take(65536))
        .read_line(&mut first)
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(&first).ok()?;
    (v.get("type")?.as_str() == Some("session")).then_some(v)
}
fn inherited_private(path: &Path, seen: &mut Vec<PathBuf>) -> bool {
    if seen.len() >= 32 || seen.iter().any(|p| p == path) {
        return true;
    }
    seen.push(path.to_path_buf());
    let Some(h) = header(path) else {
        return seen.len() > 1;
    };
    if let Some(id) = h.get("id").and_then(serde_json::Value::as_str)
        && let Some(private) = explicit_private(id)
    {
        return private;
    }
    h.get("parentSession")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|parent| {
            inherited_private(&path.parent().unwrap_or(Path::new(".")).join(parent), seen)
        })
}
/// Missing caller context hides protected data (e.g. unscoped HTTP/RPC readers).
fn visible(
    workspace: Option<&str>,
    id: Option<&str>,
    metadata: &serde_json::Value,
    caller: Option<&Caller>,
) -> bool {
    if id.is_some() && id == caller.and_then(|c| c.session_id.as_deref()) {
        return true;
    }
    let setting = id.and_then(explicit_private);
    if setting == Some(true) {
        return false;
    }
    if setting.is_none()
        && metadata
            .get("file")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|file| inherited_private(Path::new(file), &mut Vec::new()))
    {
        return false;
    }
    if let Some(cwd) = workspace {
        let root = repo_root(Path::new(cwd));
        if present(&root.join(".pi-private"))
            && caller.is_none_or(|c| repo_root(Path::new(&c.cwd)) != root)
        {
            return false;
        }
    }
    true
}
pub(crate) fn conversation_visible(conversation: &crate::models::Conversation) -> bool {
    visible(
        conversation.workspace.as_deref(),
        conversation.external_id.as_deref(),
        &conversation.metadata,
        current_caller().as_ref(),
    )
}
impl Database {
    /// Evaluate current files, not stale ingestion/index metadata. No transcript is fetched.
    pub(crate) async fn privacy_clause(
        &self,
        column: &str,
        caller: Option<&Caller>,
    ) -> Result<String> {
        let fallback = current_caller();
        let caller = caller.or(fallback.as_ref());
        let rows = sqlx::query("SELECT id,external_id,workspace,metadata FROM conversations")
            .fetch_all(self.read_pool())
            .await?;
        let denied: Vec<String> = rows
            .iter()
            .filter(|row| {
                let raw: Option<String> = row.get("metadata");
                let metadata = raw
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                !visible(
                    row.get::<Option<String>, _>("workspace").as_deref(),
                    row.get::<Option<String>, _>("external_id").as_deref(),
                    &metadata,
                    caller,
                )
            })
            .map(|row| row.get("id"))
            .collect();
        if denied.is_empty() {
            return Ok(String::new());
        }
        let json = serde_json::to_string(&denied)?.replace('\'', "''");
        Ok(format!(
            " AND {column} NOT IN (SELECT value FROM json_each('{json}'))"
        ))
    }
    pub(crate) async fn require_visible(&self, id: Uuid) -> Result<()> {
        let row =
            sqlx::query("SELECT external_id,workspace,metadata FROM conversations WHERE id=?")
                .bind(id.to_string())
                .fetch_optional(self.read_pool())
                .await?;
        if let Some(row) = row {
            let raw: Option<String> = row.get("metadata");
            let metadata = raw
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            if !visible(
                row.get::<Option<String>, _>("workspace").as_deref(),
                row.get::<Option<String>, _>("external_id").as_deref(),
                &metadata,
                current_caller().as_ref(),
            ) {
                return Err(crate::Error::Other("Conversation not found".into()));
            }
        }
        Ok(())
    }
}
