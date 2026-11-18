use anyhow::Result;
use hstry_core::{
    Database,
    db::{ListConversationsOptions, SearchMode, SearchOptions},
    models::{Conversation, Message, MessageRole, Source},
    privacy::{Caller, session_flag_path, with_caller},
    read::ReadOptions,
};
use serde_json::json;
use uuid::Uuid;

async fn conversation(db: &Database, workspace: &std::path::Path, id: &str) -> Result<Uuid> {
    let uuid = Uuid::new_v4();
    let now = chrono::Utc::now();
    let c = Conversation {
        id: uuid,
        source_id: "pi".into(),
        external_id: Some(id.into()),
        readable_id: None,
        platform_id: None,
        title: Some(format!("Needleword {id}")),
        created_at: now,
        updated_at: None,
        model: None,
        provider: None,
        workspace: Some(workspace.to_string_lossy().into_owned()),
        tokens_in: None,
        tokens_out: None,
        cost_usd: None,
        metadata: json!({}),
        harness: Some("pi".into()),
        version: 0,
        message_count: 0,
        parent_conversation_id: None,
        parent_message_idx: None,
        fork_type: None,
    };
    db.upsert_conversation(&c).await?;
    db.insert_message(&Message {
        id: Uuid::new_v4(),
        conversation_id: uuid,
        idx: 0,
        role: MessageRole::User,
        content: format!("Needleword {id}"),
        parts_json: json!([]),
        created_at: Some(now),
        model: None,
        tokens: None,
        cost_usd: None,
        metadata: json!({}),
        sender: None,
        provider: None,
        harness: None,
        client_id: None,
    })
    .await?;
    Ok(uuid)
}
#[test]
fn indexed_privacy_applies_before_limits_and_to_direct_and_cached_reads() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let repo = root.join("repo");
    let nested = repo.join("src");
    let outside = root.join("outside");
    for dir in [repo.join(".git"), nested.clone(), outside.clone()] {
        std::fs::create_dir_all(dir)?;
    }
    temp_env::with_var("XDG_STATE_HOME", Some(root.join("state")), || {
        tokio::runtime::Runtime::new()?.block_on(async {
            let db = Database::open(&root.join("test.db")).await?;
            db.upsert_source(&Source {
                id: "pi".into(),
                adapter: "pi".into(),
                path: None,
                last_sync_at: None,
                config: json!({}),
            })
            .await?;
            let hidden = conversation(&db, &nested, "one").await?;
            let public = conversation(&db, &repo, "two").await?;
            // Prime caches before changing policy; ingestion must not be required again.
            db.get_messages_cached(hidden).await?;
            let flag = session_flag_path("one");
            std::fs::create_dir_all(flag.parent().unwrap())?;
            std::fs::write(&flag, "{\"version\":1,\"private\":true}")?;
            let caller = Caller {
                cwd: repo.to_string_lossy().into_owned(),
                session_id: Some("other".into()),
            };
            with_caller(caller.clone(), async {
                for mode in [
                    SearchMode::NaturalLanguage,
                    SearchMode::Exact,
                    SearchMode::Regex,
                    SearchMode::Recent,
                ] {
                    let q = if mode == SearchMode::Recent {
                        ""
                    } else {
                        "Needleword"
                    };
                    let hits = db
                        .search(
                            q,
                            SearchOptions {
                                mode,
                                limit: Some(1),
                                ..Default::default()
                            },
                        )
                        .await?;
                    assert_eq!(
                        hits.iter().map(|h| h.conversation_id).collect::<Vec<_>>(),
                        vec![public]
                    );
                }
                assert!(db.get_conversation(hidden).await?.is_none());
                assert!(
                    db.get_conversation_by_reference(None, Some("one"), None, None, None)
                        .await?
                        .is_none()
                );
                assert!(db.get_messages(hidden).await.is_err());
                assert!(db.get_messages_cached(hidden).await.is_err());
                assert!(db.read_page(hidden, ReadOptions::default()).await.is_err());
                assert_eq!(
                    db.list_conversation_previews(ListConversationsOptions::default())
                        .await?
                        .len(),
                    1
                );
                assert_eq!(
                    db.list_conversation_summaries(ListConversationsOptions::default())
                        .await?
                        .len(),
                    1
                );
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            with_caller(
                Caller {
                    session_id: Some("one".into()),
                    ..caller.clone()
                },
                async {
                    assert!(db.get_conversation(hidden).await?.is_some());
                    assert!(!db.get_messages_cached(hidden).await?.is_empty());
                    Ok::<_, anyhow::Error>(())
                },
            )
            .await?;
            std::fs::write(repo.join(".pi-private"), "")?;
            with_caller(
                Caller {
                    cwd: outside.to_string_lossy().into_owned(),
                    session_id: None,
                },
                async {
                    assert!(
                        db.search(
                            "Needleword",
                            SearchOptions {
                                workspace: Some(repo.to_string_lossy().into_owned()),
                                ..Default::default()
                            }
                        )
                        .await?
                        .is_empty()
                    );
                    assert!(
                        db.list_conversations(ListConversationsOptions::default())
                            .await?
                            .is_empty()
                    );
                    assert!(db.get_conversation(public).await?.is_none());
                    Ok::<_, anyhow::Error>(())
                },
            )
            .await?;
            // No request context (e.g. old RPC/HTTP clients) never inherits daemon cwd.
            assert!(
                db.search("Needleword", SearchOptions::default())
                    .await?
                    .is_empty()
            );
            with_caller(caller, async {
                assert_eq!(
                    db.search("Needleword", SearchOptions::default())
                        .await?
                        .len(),
                    1
                );
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            Ok::<_, anyhow::Error>(())
        })
    })
}
