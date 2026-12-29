//! Startup ordering and incrementality of the coordinator history import:
//! launch does not wait for it, unchanged sources are not read again, and
//! whatever changed or was only partly imported is picked up.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use super::*;
use crate::app::coordinator_history::{
    HistoryImportSourceOverrides, HistoryImportSources, import_sources_blocking, run_startup_history_import,
};
use boss_engine_coordinator_chat::{
    ConversationRedactor, CredentialRedactor, Direction, Generation, GenerationStore, RedactionError, WireRecord,
};
use boss_engine_runtime::coordinator_tmux::chat_backend::{ChatLaunchContext, create_generation_after_history_import};

fn wire_line(seq: u64, direction: Direction, message: serde_json::Value) -> String {
    let record = WireRecord {
        seq,
        ts_ms: seq * 1000,
        dir: direction,
        line: message.to_string(),
        invalid: None,
    };
    format!("{}\n", serde_json::to_string(&record).unwrap())
}

/// One question and its answer, as the lines a journal records for them.
fn exchange_lines(seq: u64, session: &str, question: &str, reply: &str) -> [String; 3] {
    [
        wire_line(
            seq,
            Direction::ToAgent,
            serde_json::json!({"jsonrpc":"2.0","id":seq,"method":"session/prompt","params":{"sessionId":session,
                "prompt":[{"type":"text","text":question}]}}),
        ),
        wire_line(
            seq + 1,
            Direction::FromAgent,
            serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,
                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}}),
        ),
        wire_line(
            seq + 2,
            Direction::FromAgent,
            serde_json::json!({"jsonrpc":"2.0","id":seq,"result":{"stopReason":"end_turn"}}),
        ),
    ]
}

fn append(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// A generation holding one conversation with a single coordinator reply.
fn generation_with_reply(store: &GenerationStore, session: &str, text: &str) -> Generation {
    let generation = store.create().unwrap();
    let open = wire_line(
        1,
        Direction::ToAgent,
        serde_json::json!({"id":0,"jsonrpc":"2.0","method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
    );
    let opened = wire_line(
        2,
        Direction::FromAgent,
        serde_json::json!({"id":0,"jsonrpc":"2.0","result":{"sessionId":session}}),
    );
    let exchange = exchange_lines(3, session, "a question", text).concat();
    append(&generation.wire_path(), &[open, opened, exchange].concat());
    generation
}

fn expire(generation: &Generation) {
    let expired = std::time::SystemTime::now() - Duration::from_secs(30 * 86400);
    for path in [generation.wire_path(), generation.dir().to_path_buf()] {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(expired))
            .unwrap();
    }
}

fn use_store_root(state: &TestServer, root: &Path) {
    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .generation_store_root_override(root.to_path_buf())
            .build(),
    ));
}

fn stored_history(state: &TestServer) -> String {
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    serde_json::to_string(&page).unwrap()
}

/// The generation a coordinator launch would get while an import holds the
/// history lock, with the launch context wired the way production wires it.
async fn create_replacement(state: &TestServer, root: &Path) -> Generation {
    let lifecycle = state.coordinator.tmux_lock.lock().await;
    let ctx = state.coordinator_chat_launch_context(&lifecycle);
    create_generation_after_history_import(
        root.to_path_buf(),
        ctx.history_import_barrier.as_ref(),
        ctx.launch_ahead_of_history_import,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn launch_does_not_wait_for_a_held_history_import_but_retention_does() {
    let (state, dir) = test_server_state();
    let root = dir.path().join("generations");
    let store = GenerationStore::new(&root);
    let old = generation_with_reply(&store, "slow-session", "reply still awaiting import");
    expire(&old);
    use_store_root(&state, &root);

    // The import, however slow, is whoever holds this lock.
    let history = state.coordinator.history_import_lock.lock().await;
    let replacement = tokio::time::timeout(Duration::from_secs(30), create_replacement(&state, &root))
        .await
        .expect("launch must not wait for the history import");
    assert!(replacement.dir().exists());
    assert!(old.dir().exists(), "retention must not outrun the import");

    let redactor = state.conversation_redactor();
    let report = import_sources_blocking(
        &state.work_db,
        redactor.as_ref(),
        HistoryImportSources::builder()
            .generation_store_root(&root)
            .skip_live_generation_id(replacement.id())
            .build(),
        None,
        &|| true,
    )
    .unwrap();
    assert_eq!(report.sessions_imported, 1);
    drop(history);

    tokio::time::timeout(Duration::from_secs(30), async {
        while old.dir().exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retention runs once the import lets go");
    assert!(replacement.dir().exists());
    assert!(stored_history(&state).contains("reply still awaiting import"));
}

#[tokio::test]
async fn turning_launch_ahead_off_makes_generation_creation_wait_for_the_import() {
    let (state, dir) = test_server_state();
    let root = dir.path().join("generations");
    let store = GenerationStore::new(&root);
    let old = generation_with_reply(&store, "slow-session", "reply still awaiting import");
    expire(&old);
    use_store_root(&state, &root);
    state
        .feature_flags
        .set(
            boss_feature_flags::COORDINATOR_LAUNCH_AHEAD_OF_HISTORY_IMPORT_FLAG,
            false,
        )
        .unwrap();

    let history = state.coordinator.history_import_lock.lock().await;
    let mut creation = Box::pin(create_replacement(&state, &root));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut creation)
            .await
            .is_err()
    );
    assert_eq!(store.list_generations().unwrap().len(), 1);
    drop(history);
    let replacement = tokio::time::timeout(Duration::from_secs(30), creation).await.unwrap();
    assert!(replacement.dir().exists());
    assert!(!old.dir().exists());
}

#[tokio::test]
async fn unchanged_history_is_not_read_again_and_changes_are_picked_up() {
    let (state, dir) = test_server_state();
    let root = dir.path().join("generations");
    let store = GenerationStore::new(&root);
    let generation = generation_with_reply(&store, "journal-session", "first journal reply");
    let claude = dir.path().join("transcripts");
    fs::create_dir_all(&claude).unwrap();
    let transcript = claude.join("legacy.jsonl");
    let transcript_reply = |uuid: &str, text: &str| {
        let line = serde_json::json!({"type":"assistant", "uuid":uuid, "sessionId":"legacy-session",
            "message":{"content":[{"type":"text","text":text}]}});
        format!("{line}\n")
    };
    append(&transcript, &transcript_reply("one", "first transcript reply"));
    use_store_root(&state, &root);
    state
        .coordinator
        .chat
        .lock()
        .unwrap()
        .main_mut()
        .test_history_import_override = Some(HistoryImportSourceOverrides {
        claude_projects_dir: Some(claude.clone()),
        codex_homes: Vec::new(),
    });
    let import = || async { run_startup_history_import(&state, true).await.unwrap() };

    let first = import().await;
    assert_eq!((first.sessions_imported, first.sources_read), (2, 2));

    let unchanged = import().await;
    assert_eq!(unchanged.sources_read, 0);
    assert_eq!(unchanged.sources_unchanged, 2);
    assert_eq!((unchanged.turns_upserted, unchanged.items_written), (0, 0));

    // A journal that was still being written when last imported, ending in
    // half a record, and then completed.
    let [question, reply, end] = exchange_lines(6, "journal-session", "one more", "a late journal reply");
    let (head, tail) = reply.split_at(reply.len() / 2);
    append(&generation.wire_path(), &[&question, head].concat());
    let torn = import().await;
    assert_eq!((torn.sources_read, torn.sources_unchanged), (1, 1));
    append(&generation.wire_path(), &[tail, &end].concat());
    assert_eq!(import().await.sources_read, 1);
    assert!(stored_history(&state).contains("a late journal reply"));

    append(&transcript, &transcript_reply("two", "second transcript reply"));
    let grown = import().await;
    assert_eq!((grown.sources_read, grown.sources_unchanged), (1, 1));

    let history = stored_history(&state);
    for text in [
        "first journal reply",
        "first transcript reply",
        "second transcript reply",
    ] {
        assert!(history.contains(text), "lost {text:?}");
    }

    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_INCREMENTAL_HISTORY_IMPORT_FLAG, false)
        .unwrap();
    let full = import().await;
    assert_eq!((full.sources_read, full.sources_unchanged), (2, 0));
}

struct RejectingRedactor;

impl ConversationRedactor for RejectingRedactor {
    fn redact_message(&self, _: &str, _: &CredentialRedactor) -> Result<Option<String>, RedactionError> {
        Err(RedactionError::Failed("forced redaction failure".to_owned()))
    }
}

#[tokio::test]
async fn a_source_whose_import_did_not_complete_is_read_again() {
    let (state, dir) = test_server_state();
    let root = dir.path().join("generations");
    generation_with_reply(&GenerationStore::new(&root), "journal-session", "reply worth keeping");
    let sources = || HistoryImportSources::builder().generation_store_root(&root).build();
    let import = |redactor: &dyn ConversationRedactor| {
        import_sources_blocking(&state.work_db, redactor, sources(), None, &|| true).unwrap()
    };

    assert_eq!(import(&RejectingRedactor).skipped_errors, 1);
    let redactor = state.conversation_redactor();
    let retried = import(redactor.as_ref());
    assert_eq!((retried.sources_read, retried.sessions_imported), (1, 1));
    assert!(stored_history(&state).contains("reply worth keeping"));
    assert_eq!(import(redactor.as_ref()).sources_read, 0);
}

#[tokio::test]
async fn a_source_mentioning_nonexistent_work_ids_is_marked_imported() {
    let (state, dir) = test_server_state();
    let root = dir.path().join("generations");
    generation_with_reply(
        &GenerationStore::new(&root),
        "missing-ids-session",
        "checking task_missing0001 and proj_missing0001",
    );
    let redactor = state.conversation_redactor();
    let import = || {
        import_sources_blocking(
            &state.work_db,
            redactor.as_ref(),
            HistoryImportSources::builder().generation_store_root(&root).build(),
            None,
            &|| true,
        )
        .unwrap()
    };

    let first = import();
    assert_eq!((first.sources_read, first.sessions_imported), (1, 1));
    assert!(stored_history(&state).contains("task_missing0001"));

    let second = import();
    assert_eq!(second.sources_read, 0);
    assert_eq!(second.sources_unchanged, 1);
}

#[tokio::test]
async fn a_failed_attribution_lookup_leaves_the_source_unmarked_until_it_succeeds() {
    use boss_work_db::WorkDbTestCreators;

    let (state, dir) = test_server_state();
    let product = create_test_product(&state.work_db);
    let task = state
        .work_db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Attributed task")
                .description("desc")
                .build(),
        )
        .unwrap();
    let root = dir.path().join("generations");
    generation_with_reply(
        &GenerationStore::new(&root),
        "lookup-error-session",
        &format!("following up on {}", task.id),
    );

    let conn = rusqlite::Connection::open(state.work_db.path()).unwrap();
    let original_effort: Option<String> = conn
        .query_row("SELECT effort_level FROM tasks WHERE id = ?1", [&task.id], |row| {
            row.get(0)
        })
        .unwrap();
    conn.execute("UPDATE tasks SET effort_level = 'invalid' WHERE id = ?1", [&task.id])
        .unwrap();

    let redactor = state.conversation_redactor();
    let import = || {
        import_sources_blocking(
            &state.work_db,
            redactor.as_ref(),
            HistoryImportSources::builder().generation_store_root(&root).build(),
            None,
            &|| true,
        )
        .unwrap()
    };

    let first = import();
    assert_eq!((first.sources_read, first.sessions_imported), (1, 1));
    let unattributed = state
        .work_db
        .fetch_coordinator_history_page(None, Some(&product.id), 50)
        .unwrap();
    assert!(
        unattributed.items.is_empty(),
        "lookup error should prevent attribution on the failing pass"
    );

    conn.execute(
        "UPDATE tasks SET effort_level = ?1 WHERE id = ?2",
        rusqlite::params![original_effort, &task.id],
    )
    .unwrap();

    let retried = import();
    assert_eq!(retried.sources_read, 1);
    let attributed = state
        .work_db
        .fetch_coordinator_history_page(None, Some(&product.id), 50)
        .unwrap();
    assert!(
        serde_json::to_string(&attributed).unwrap().contains(&task.id),
        "expected turn referencing {} to be attributed to {}",
        task.id,
        product.id
    );

    let settled = import();
    assert_eq!(settled.sources_read, 0);
    assert_eq!(settled.sources_unchanged, 1);
}
