//! Journals recorded from real opencode under `boss-agent-host`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_engine_worker_conversation::{ConversationHub, Limits, RunInfo, RunSource, ViewSink};
use boss_protocol::{
    CoordinatorChatAgentStatus, CoordinatorChatItem, CoordinatorChatItemKind as Kind, CoordinatorChatMessageRole,
    CoordinatorChatToolStatus, WorkerConversationView,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const JOURNAL: &str = include_str!("../testdata/opencode-acp-journal.jsonl");
/// The Bedrock plugin's sidecar from the same recorded run.
const THROTTLE: &str = r#"{"ts_ms":1798029957220,"call_id":"627b38af-55f8-4f93-b20d-ec7712430a55","status":429,"attempt":0,"streak":1,"backoff_ms":289,"x-amzn-requestid":"mock-throttle-1"}
{"ts_ms":1798029957511,"call_id":"627b38af-55f8-4f93-b20d-ec7712430a55","status":200,"attempt":1,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-2"}
{"ts_ms":1798029957659,"call_id":"077111be-21ac-4a18-beac-60cda00703d5","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-3"}
{"ts_ms":1798029957717,"call_id":"1b374b40-ca9f-4cf5-8fdb-74ce6744b6e6","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-4"}
{"ts_ms":1798029957733,"call_id":"284ab6bf-30fb-4dd0-a847-e12900dda8f2","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-5"}
{"ts_ms":1798029957796,"call_id":"25472285-cc3b-47bd-9a30-d3a1ada70f06","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-6"}
{"ts_ms":1798029957855,"call_id":"921c245f-7a5b-4a83-964a-45bd0880f364","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-7"}
{"ts_ms":1798029957870,"call_id":"f0f343a2-14d8-4a6f-888f-fc7a34c5312c","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-8"}
{"ts_ms":1798029957899,"call_id":"ea26f4ee-4f3d-494b-8361-0896352ba24a","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-9"}
{"ts_ms":1798029957921,"call_id":"07f5d6fb-541a-4d07-ba4c-7a2888da9599","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-10"}
{"ts_ms":1798029957947,"call_id":"5190afca-aab7-4568-9439-4f156144157a","status":200,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-success-11"}
{"ts_ms":1798029957978,"call_id":"248aa7f6-c8fc-48dc-bb1b-7a6dfabdcd44","status":403,"attempt":0,"streak":0,"backoff_ms":0,"x-amzn-requestid":"mock-expired-token"}
"#;
const RUN: &str = "exec_recorded";

#[derive(Clone)]
struct Source {
    journal: PathBuf,
    live: bool,
    secrets: Vec<String>,
}

impl RunSource for Source {
    fn lookup(&self, _run_id: &str) -> Result<RunInfo, String> {
        Ok(RunInfo {
            journal: self.journal.clone(),
            status: if self.live { "running" } else { "completed" }.to_owned(),
            live: self.live,
            secrets: self.secrets.clone(),
        })
    }
}

fn source(dir: &Path) -> Source {
    Source {
        journal: dir.join("acp-journal.jsonl"),
        live: false,
        secrets: Vec::new(),
    }
}

/// The recording, written as far as `lines` journal records.
fn recorded(lines: usize) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_journal(dir.path(), lines);
    std::fs::write(dir.path().join("throttle-events.jsonl"), THROTTLE).unwrap();
    dir
}

fn write_journal(dir: &Path, lines: usize) {
    let journal: String = JOURNAL.split_inclusive('\n').take(lines).collect();
    std::fs::write(dir.join("acp-journal.jsonl"), journal).unwrap();
}

fn hub(source: Source, limits: Limits) -> Arc<ConversationHub<Source>> {
    Arc::new(ConversationHub::new(source, limits))
}

async fn whole(source: Source) -> WorkerConversationView {
    hub(source, Limits::default()).page(RUN, None, None).await
}

fn tool<'a>(items: &'a [CoordinatorChatItem], call: &str) -> &'a boss_protocol::CoordinatorChatToolCallItem {
    items
        .iter()
        .find_map(|item| match &item.kind {
            Kind::ToolCall(tool) if tool.tool_call_id == call => Some(tool),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool call {call}"))
}

fn notices(items: &[CoordinatorChatItem]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            Kind::Notice(notice) => Some(notice.text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_recorded_run_reads_as_chat_items() {
    let dir = recorded(usize::MAX);
    let view = whole(source(dir.path())).await;
    assert_eq!(view.unavailable, None);
    assert_eq!(view.run_status.as_deref(), Some("completed"));
    assert!(!view.has_older);

    let prompts: Vec<&str> = view
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            Kind::Message(message) if message.role == CoordinatorChatMessageRole::Engine => Some(message.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts.first(), Some(&"Exercise the root and subagent contract."));
    assert!(prompts.contains(&"A second turn."));

    let ran = tool(&view.items, "call-bash-1");
    assert_eq!(ran.status, CoordinatorChatToolStatus::Completed);
    assert_eq!(ran.tool_name.as_deref(), Some("bash"));
    assert!(ran.output.is_some());

    let denied = tool(&view.items, "call-bash-2");
    assert_eq!(denied.status, CoordinatorChatToolStatus::Failed);
    assert_eq!(denied.non_execution_kind.as_deref(), Some("permission-rule"));

    let agents: Vec<_> = view
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            Kind::Agent(agent) => Some(agent),
            _ => None,
        })
        .collect();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].name, "subagent guard contract");
    assert_eq!(agents[0].status, CoordinatorChatAgentStatus::Completed);

    let notices = notices(&view.items);
    assert!(notices.contains(&"Worker session started"), "{notices:?}");
    assert!(
        notices.contains(&"Rate limited by Bedrock (HTTP 429): succeeded after 1 rate-limited attempt(s)"),
        "{notices:?}"
    );
    assert!(
        notices.iter().any(|text| text.contains("mock credential expired")),
        "{notices:?}"
    );
    assert!(!notices.iter().any(|text| text.contains("Coordinator")), "{notices:?}");
    assert_eq!(view.state.api_retry, None);
}

#[tokio::test]
async fn a_live_run_shows_the_rate_limit_it_is_waiting_out() {
    // Up to the first prompt, with the sidecar holding only its 429.
    let dir = recorded(6);
    let first = THROTTLE.lines().next().unwrap();
    std::fs::write(dir.path().join("throttle-events.jsonl"), format!("{first}\n")).unwrap();
    let mut live = source(dir.path());
    live.live = true;

    let view = whole(live).await;
    let retry = view.state.api_retry.expect("waiting");
    assert_eq!((retry.attempt, retry.max_retries, retry.retry_delay_ms), (1, 6, 289));
    assert!(
        notices(&view.items)
            .iter()
            .any(|text| text.ends_with("waiting 0.3s to retry"))
    );

    assert_eq!(whole(source(dir.path())).await.state.api_retry, None);
}

#[derive(Clone, Default)]
struct Viewer {
    watching: Arc<AtomicBool>,
    views: Arc<Mutex<Vec<WorkerConversationView>>>,
}

impl ViewSink for Viewer {
    async fn watched(&self, _run_id: &str) -> bool {
        self.watching.load(Ordering::SeqCst)
    }

    async fn publish(&self, _run_id: &str, view: WorkerConversationView) {
        self.views.lock().unwrap().push(view);
    }
}

fn merge(held: &mut BTreeMap<String, CoordinatorChatItem>, view: &WorkerConversationView) {
    if view.reset {
        held.clear();
    }
    held.extend(view.items.iter().map(|item| (item.id.clone(), item.clone())));
}

fn by_id(view: &WorkerConversationView) -> BTreeMap<String, CoordinatorChatItem> {
    let mut held = BTreeMap::new();
    merge(&mut held, view);
    assert_eq!(held.len(), view.items.len(), "an item id repeated");
    held
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn history_plus_updates_matches_a_reading_after_a_restart() {
    let dir = recorded(20);
    let mut live = source(dir.path());
    live.live = true;
    let limits = Limits {
        poll: Duration::from_millis(5),
        ..Default::default()
    };
    let viewer = Viewer::default();
    viewer.watching.store(true, Ordering::SeqCst);
    let engine = hub(live.clone(), limits);
    engine.follow(RUN, viewer.clone());
    let mut held = by_id(&engine.page(RUN, None, None).await);

    let expected = by_id(&whole(live.clone()).await);
    assert_eq!(held, expected);

    // The worker writes the rest, ending part-way through a record once.
    let half = JOURNAL.split_inclusive('\n').take(40).map(str::len).sum::<usize>();
    std::fs::write(&live.journal, &JOURNAL[..half + 20]).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    std::fs::write(&live.journal, JOURNAL).unwrap();

    let restarted = by_id(&whole(live).await);
    until("the updates", || {
        let mut seen = held.clone();
        for view in viewer.views.lock().unwrap().iter() {
            merge(&mut seen, view);
        }
        seen == restarted
    })
    .await;
    for view in viewer.views.lock().unwrap().iter() {
        assert!(!view.reset);
        merge(&mut held, view);
    }
    assert_eq!(held, restarted);
    viewer.watching.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn a_rewritten_journal_tells_the_viewer_to_start_again() {
    let dir = recorded(usize::MAX);
    let mut live = source(dir.path());
    live.live = true;
    let limits = Limits {
        poll: Duration::from_millis(5),
        ..Default::default()
    };
    let viewer = Viewer::default();
    viewer.watching.store(true, Ordering::SeqCst);
    let engine = hub(live, limits);
    engine.follow(RUN, viewer.clone());
    engine.page(RUN, None, None).await;

    // A new agent host truncates the journal and stamps its own records.
    let restarted: String = JOURNAL
        .lines()
        .take(6)
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            record["ts_ms"] = json!(record["ts_ms"].as_u64().unwrap() + 60_000);
            format!("{record}\n")
        })
        .collect();
    std::fs::write(dir.path().join("acp-journal.jsonl"), restarted).unwrap();

    until("a reset", || viewer.views.lock().unwrap().iter().any(|view| view.reset)).await;
    viewer.watching.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn paging_walks_all_history_within_a_small_window() {
    let dir = recorded(usize::MAX);
    let everything = by_id(&whole(source(dir.path())).await);
    let engine = hub(
        source(dir.path()),
        Limits {
            window_items: 3,
            ..Default::default()
        },
    );
    let mut walked = BTreeMap::new();
    let mut before = None;
    loop {
        let view = engine.page(RUN, before, Some(2)).await;
        for item in &view.items {
            assert!(
                walked.insert(item.id.clone(), item.clone()).is_none(),
                "{} repeated",
                item.id
            );
        }
        if !view.has_older {
            break;
        }
        before = Some(view.items.first().expect("older items").seq);
    }
    let ids = |items: &BTreeMap<String, CoordinatorChatItem>| items.keys().cloned().collect::<Vec<_>>();
    assert_eq!(ids(&walked), ids(&everything));
}

#[tokio::test]
async fn long_text_is_truncated_and_secrets_are_removed() {
    let dir = recorded(usize::MAX);
    // The recording, with an enormous brief and tool result that carry secrets.
    let secret = "run-secret-value-123456";
    let enormous = format!("{secret} ghp_{} {}", "a".repeat(36), "x".repeat(400_000));
    let journal: String = JOURNAL
        .lines()
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            let mut message: Value = serde_json::from_str(record["line"].as_str().unwrap()).unwrap();
            if message["method"] == "session/prompt" {
                message["params"]["prompt"][0]["text"] = json!(enormous);
            }
            let update = &mut message["params"]["update"];
            if update["toolCallId"] == "call-bash-1" && update["status"] == "completed" {
                update["rawOutput"] = json!({"output": enormous});
                update["content"] = json!([{"type": "content", "content": {"type": "text", "text": enormous}}]);
            }
            record["line"] = json!(message.to_string());
            format!("{record}\n")
        })
        .collect();
    std::fs::write(dir.path().join("acp-journal.jsonl"), journal).unwrap();
    let mut source = source(dir.path());
    source.secrets = vec![secret.to_owned()];

    let limits = Limits {
        page_bytes: 100_000,
        ..Default::default()
    };
    let view = hub(source.clone(), limits).page(RUN, None, None).await;
    assert!(view.has_older, "the byte budget should split this history");
    let sent = serde_json::to_string(&view).unwrap();
    assert!(sent.len() < 200_000, "{} bytes", sent.len());

    let everything = serde_json::to_string(&whole(source).await).unwrap();
    assert!(everything.contains("[truncated]"));
    assert!(everything.len() < 600_000, "{} bytes", everything.len());
    assert!(!everything.contains(secret) && !everything.contains("ghp_aaaa"));
}

#[tokio::test]
async fn a_run_without_a_journal_is_empty_while_live_and_explained_after() {
    let dir = tempfile::tempdir().unwrap();
    let mut live = source(dir.path());
    live.live = true;
    let view = whole(live).await;
    assert_eq!((view.items.len(), view.unavailable), (0, None));
    assert!(whole(source(dir.path())).await.unavailable.is_some());
}
