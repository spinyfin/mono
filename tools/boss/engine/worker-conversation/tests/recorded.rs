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
    throttle_events: Option<PathBuf>,
    live: bool,
    secrets: Vec<String>,
}

impl RunSource for Source {
    fn lookup(&self, _run_id: &str) -> Result<RunInfo, String> {
        Ok(RunInfo::builder()
            .journal(self.journal.clone())
            .maybe_throttle_events(self.throttle_events.clone())
            .maybe_root(self.journal.parent().map(Path::to_path_buf))
            .status(if self.live { "running" } else { "completed" })
            .live(self.live)
            .secrets(self.secrets.clone())
            .build())
    }
}

fn source(dir: &Path) -> Source {
    Source {
        journal: dir.join("acp-journal.jsonl"),
        throttle_events: Some(dir.join("throttle-events.jsonl")),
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
async fn a_recorded_run_without_a_throttle_sidecar_loads_live_and_finished() {
    let dir = tempfile::tempdir().unwrap();
    write_journal(dir.path(), usize::MAX);
    let mut no_sidecar = source(dir.path());
    no_sidecar.throttle_events = None;

    for live in [true, false] {
        no_sidecar.live = live;
        let view = whole(no_sidecar.clone()).await;
        assert_eq!(view.unavailable, None);
        assert_eq!(
            view.run_status.as_deref(),
            Some(if live { "running" } else { "completed" })
        );
        assert_eq!(
            tool(&view.items, "call-bash-1").status,
            CoordinatorChatToolStatus::Completed
        );
        let notices = notices(&view.items);
        assert!(
            !notices.iter().any(|text| text.contains("Rate limited by Bedrock")),
            "expected no Bedrock rate-limit notices without a sidecar: {notices:?}"
        );
    }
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

    let ended = whole(source(dir.path())).await;
    assert_eq!(ended.state.api_retry, None);
    assert_abandoned(&ended.items);
}

fn assert_abandoned(items: &[CoordinatorChatItem]) {
    let notices = notices(items);
    assert!(
        notices
            .iter()
            .any(|text| text.ends_with("abandoned after 1 rate-limited attempt(s)")),
        "{notices:?}"
    );
}

#[tokio::test]
async fn a_rate_limited_request_that_then_errors_is_not_reported_as_succeeded() {
    let dir = recorded(6);
    let now = record_times()[5];
    for status in [403, 500, 503] {
        let sidecar = throttle(now + 1, "call", 429, 500) + &throttle(now + 2, "call", status, 0);
        std::fs::write(dir.path().join("throttle-events.jsonl"), sidecar).unwrap();
        let view = whole(source(dir.path())).await;
        let expected =
            format!("Rate limited by Bedrock (HTTP 429): failed with HTTP {status} after 1 rate-limited attempt(s)");
        let notices = notices(&view.items);
        assert!(notices.contains(&expected.as_str()), "{notices:?}");
    }
}

/// Follows a run waiting out a `429`, then expects `end` to have the viewer
/// told the retry was abandoned.
async fn follow_until_abandoned(end: impl FnOnce(&Path, &AtomicBool)) {
    let dir = recorded(6);
    let sidecar = throttle(record_times()[5] + 1, "call", 429, 500);
    std::fs::write(dir.path().join("throttle-events.jsonl"), sidecar).unwrap();
    let live = Arc::new(AtomicBool::new(true));
    let limits = Limits {
        poll: Duration::from_millis(5),
        ..Default::default()
    };
    let viewer = Viewer::default();
    viewer.watching.store(true, Ordering::SeqCst);
    let engine = Arc::new(ConversationHub::new(Ending(source(dir.path()), live.clone()), limits));
    engine.follow(RUN, viewer.clone());
    let mut held = by_id(&engine.page(RUN, None, None).await);
    let id = "rate-limit-call";
    let text = |held: &BTreeMap<String, CoordinatorChatItem>| notices(&[held[id].clone()])[0].to_owned();
    assert!(text(&held).ends_with("to retry"), "{}", text(&held));

    end(dir.path(), &live);

    until("the abandoned notice", || {
        for view in viewer.views.lock().unwrap().iter() {
            merge(&mut held, view);
        }
        text(&held).ends_with("abandoned after 1 rate-limited attempt(s)")
    })
    .await;
    viewer.watching.store(false, Ordering::SeqCst);
}

/// A run that is live until its flag is cleared.
struct Ending(Source, Arc<AtomicBool>);

impl RunSource for Ending {
    fn lookup(&self, run_id: &str) -> Result<RunInfo, String> {
        let mut source = self.0.clone();
        source.live = self.1.load(Ordering::SeqCst);
        source.lookup(run_id)
    }
}

#[tokio::test]
async fn a_follower_is_told_a_retry_was_abandoned_when_the_journal_moves_on() {
    follow_until_abandoned(|dir, _| write_journal(dir, usize::MAX)).await;
}

#[tokio::test]
async fn a_follower_is_told_a_retry_was_abandoned_when_the_run_ends() {
    follow_until_abandoned(|_, live| live.store(false, Ordering::SeqCst)).await;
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
            if message["result"]["agentInfo"].is_object() {
                message["result"]["agentInfo"]["name"] = json!(enormous);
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

    let view = whole(source).await;
    let agent_name = view.state.agent_name.as_deref().expect("an agent name");
    assert!(agent_name.len() < 5_000, "{} bytes", agent_name.len());
    let everything = serde_json::to_string(&view).unwrap();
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

#[tokio::test]
async fn a_pattern_credential_across_the_tool_cut_leaves_no_prefix() {
    let dir = recorded(usize::MAX);
    // Tool text is cut after 4000 characters, part way into the token.
    let output = format!("{} ghp_{} end", "x".repeat(3_988), "a".repeat(36));
    let journal: String = JOURNAL
        .lines()
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            let mut message: Value = serde_json::from_str(record["line"].as_str().unwrap()).unwrap();
            let update = &mut message["params"]["update"];
            if update["toolCallId"] == "call-bash-1" && update["status"] == "completed" {
                update["rawOutput"] = json!({"output": output});
                update["content"] = json!([{"type": "content", "content": {"type": "text", "text": output}}]);
            }
            record["line"] = json!(message.to_string());
            format!("{record}\n")
        })
        .collect();
    std::fs::write(dir.path().join("acp-journal.jsonl"), journal).unwrap();
    let view = whole(source(dir.path())).await;
    let shown = tool(&view.items, "call-bash-1").output.clone().expect("output");
    assert!(shown.contains("xxxx") && !shown.contains("ghp_"), "{shown}");
}

/// A run whose launch credential is replaced while it is being watched.
struct Rotating(Source, Arc<Mutex<String>>);

impl RunSource for Rotating {
    fn lookup(&self, run_id: &str) -> Result<RunInfo, String> {
        let mut info = self.0.lookup(run_id)?;
        info.secrets = vec![self.1.lock().unwrap().clone()];
        Ok(info)
    }
}

#[tokio::test]
async fn a_rotated_credential_stays_redacted() {
    let dir = recorded(usize::MAX);
    let old = "launch-token-before-rotation";
    let journal = JOURNAL.replace("A second turn.", old);
    std::fs::write(dir.path().join("acp-journal.jsonl"), journal).unwrap();
    let mut live = source(dir.path());
    live.live = true;
    let current = Arc::new(Mutex::new(old.to_owned()));
    let engine = Arc::new(ConversationHub::new(Rotating(live, current.clone()), Limits::default()));
    let viewer = Viewer::default();
    viewer.watching.store(true, Ordering::SeqCst);
    engine.follow(RUN, viewer.clone());
    let before = serde_json::to_string(&engine.page(RUN, None, None).await).unwrap();
    assert!(!before.contains(old));

    *current.lock().unwrap() = "launch-token-after-rotation".to_owned();
    let after = serde_json::to_string(&engine.page(RUN, None, None).await).unwrap();
    assert!(after.contains("[redacted]") && !after.contains(old));
    viewer.watching.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn an_older_page_keeps_a_rotated_credential_redacted() {
    let dir = recorded(usize::MAX);
    let old = "launch-token-before-rotation";
    let journal = JOURNAL.replace("Exercise the root and subagent contract.", old);
    std::fs::write(dir.path().join("acp-journal.jsonl"), journal).unwrap();
    let mut live = source(dir.path());
    live.live = true;
    let current = Arc::new(Mutex::new(old.to_owned()));
    // Too small a window to still hold the first prompt.
    let limits = Limits {
        window_items: 3,
        ..Default::default()
    };
    let engine = Arc::new(ConversationHub::new(Rotating(live, current.clone()), limits));
    let viewer = Viewer::default();
    viewer.watching.store(true, Ordering::SeqCst);
    engine.follow(RUN, viewer.clone());
    assert!(engine.page(RUN, None, None).await.has_older);

    *current.lock().unwrap() = "launch-token-after-rotation".to_owned();
    // The first prompt is journal record 6.
    let older = serde_json::to_string(&engine.page(RUN, Some(7), None).await).unwrap();
    assert!(older.contains("[redacted]") && !older.contains(old), "{older}");
    viewer.watching.store(false, Ordering::SeqCst);
}

fn throttle(ts_ms: u64, call: &str, status: u16, backoff_ms: u64) -> String {
    format!(
        "{}\n",
        json!({"ts_ms": ts_ms, "call_id": call, "status": status, "streak": 1, "backoff_ms": backoff_ms})
    )
}

fn record_times() -> Vec<u64> {
    JOURNAL
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["ts_ms"].as_u64().unwrap())
        .collect()
}

#[tokio::test]
async fn another_requests_success_does_not_hide_a_waiting_one() {
    let dir = recorded(6);
    let now = record_times()[5];
    let sidecar = throttle(now + 1, "first", 429, 500) + &throttle(now + 2, "second", 200, 0);
    std::fs::write(dir.path().join("throttle-events.jsonl"), sidecar).unwrap();
    let mut live = source(dir.path());
    live.live = true;
    let retry = whole(live).await.state.api_retry.expect("a retry in progress");
    assert_eq!(retry.retry_delay_ms, 500);
}

#[tokio::test]
async fn older_pages_keep_their_rate_limit_notices() {
    let dir = recorded(usize::MAX);
    // One throttled request at each distinct time, so each has its own place.
    let mut times = record_times();
    times.dedup();
    let sidecar: String = times
        .iter()
        .enumerate()
        .map(|(index, ts_ms)| throttle(*ts_ms, &format!("call-{index}"), 429, 1))
        .collect();
    std::fs::write(dir.path().join("throttle-events.jsonl"), sidecar).unwrap();
    let everything = by_id(&whole(source(dir.path())).await);
    assert!(everything.keys().filter(|id| id.starts_with("rate-limit-")).count() > 3);

    // A view this small remembers only three throttled requests at a time.
    let engine = hub(
        source(dir.path()),
        Limits {
            max_page_items: 2,
            ..Default::default()
        },
    );
    let mut walked = BTreeMap::new();
    let mut before = None;
    loop {
        let view = engine.page(RUN, before, Some(2)).await;
        walked.extend(by_id(&view));
        if !view.has_older {
            break;
        }
        before = Some(view.items.first().expect("older items").seq);
    }
    assert_eq!(walked.keys().collect::<Vec<_>>(), everything.keys().collect::<Vec<_>>());
}

#[tokio::test]
async fn a_rewritten_sidecar_tells_the_viewer_to_start_again() {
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

    let rewritten = throttle(record_times()[0], "other", 429, 1);
    std::fs::write(dir.path().join("throttle-events.jsonl"), rewritten).unwrap();

    until("a reset", || viewer.views.lock().unwrap().iter().any(|view| view.reset)).await;
    viewer.watching.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn a_record_too_large_to_read_is_left_out_and_said_so() {
    let dir = recorded(usize::MAX);
    let mut lines: Vec<String> = JOURNAL.lines().map(str::to_owned).collect();
    let huge = json!({"seq": 7, "ts_ms": 0, "dir": "from_agent", "line": "x".repeat(21 << 20)});
    lines.insert(6, huge.to_string());
    std::fs::write(dir.path().join("acp-journal.jsonl"), lines.join("\n") + "\n").unwrap();
    let view = whole(source(dir.path())).await;
    assert!(
        notices(&view.items).iter().any(|text| text.contains("too large")),
        "{:?}",
        notices(&view.items)
    );
    // Reading carries on past it.
    assert_eq!(
        tool(&view.items, "call-bash-1").status,
        CoordinatorChatToolStatus::Completed
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_that_links_elsewhere_is_not_read() {
    let real = recorded(usize::MAX);
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        real.path().join("acp-journal.jsonl"),
        dir.path().join("acp-journal.jsonl"),
    )
    .unwrap();
    let view = whole(source(dir.path())).await;
    assert!(view.items.is_empty() && view.unavailable.is_some(), "{view:?}");
}

fn wire_line(seq: u64, ts_ms: u64, dir: &str, frame: Value) -> String {
    json!({
        "seq": seq,
        "ts_ms": ts_ms,
        "dir": dir,
        "line": frame.to_string(),
    })
    .to_string()
}

#[tokio::test]
async fn streamed_chunks_join_verbatim_while_streaming_and_separate_around_tools() {
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("acp-journal.jsonl");
    let mut lines = vec![
        wire_line(
            1,
            1_000,
            "to_agent",
            json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/ws"}}),
        ),
        wire_line(
            2,
            1_005,
            "from_agent",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "ses_x"}}),
        ),
        wire_line(
            3,
            1_010,
            "to_agent",
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {"sessionId": "ses_x", "prompt": [{"type": "text", "text": "Run validation."}]}}),
        ),
        // Exact recorded journal lines 630 and 631 while still streaming (turn 2 still open).
        r#"{"seq":630,"ts_ms":1798266384081,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"ses_x\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"msg_2b107658b001j0XjwO7QMxll8W\",\"content\":{\"type\":\"text\",\"text\":\"` field.\\n- Targeted Baz\"}}}}"}"#.to_owned(),
        r#"{"seq":631,"ts_ms":1798266384092,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"ses_x\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"msg_2b107658b001j0XjwO7QMxll8W\",\"content\":{\"type\":\"text\",\"text\":\"el tests passed; all required Buildkite\"}}}}"}"#.to_owned(),
    ];
    std::fs::write(&journal_path, lines.join("\n") + "\n").unwrap();

    let mut live_source = source(dir.path());
    live_source.live = true;
    let engine = hub(live_source, Limits::default());
    let mid_stream = engine.page(RUN, None, None).await;
    let in_progress = mid_stream
        .in_progress
        .expect("streaming message must be visible in progress");
    assert_eq!(
        in_progress.text,
        "` field.\n- Targeted Bazel tests passed; all required Buildkite"
    );
    assert!(
        !mid_stream.items.iter().any(|item| matches!(
            &item.kind,
            Kind::Message(msg) if msg.role == CoordinatorChatMessageRole::Coordinator
        )),
        "in-progress message must not fragment into completed items before flush: {:?}",
        mid_stream.items
    );

    // Append space-only chunk, continuation with leading/internal spaces, an intervening
    // tool call, and a second message reusing the same messageId.
    for (seq, chunk) in [
        (632, " "),
        (633, "checks are green.\n- No "),
        (634, "findings\n  kept indentation"),
    ] {
        lines.push(wire_line(
            seq,
            1798266384100 + seq,
            "from_agent",
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "ses_x",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                        "content": {"type": "text", "text": chunk}
                    }
                }
            }),
        ));
    }
    lines.push(wire_line(
        635,
        1798266384800,
        "from_agent",
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "ses_x",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-between",
                    "title": "bash",
                    "kind": "execute",
                    "status": "completed",
                    "rawInput": {"command": "jj diff"},
                    "rawOutput": {"output": ""}
                }
            }
        }),
    ));
    for (seq, chunk) in [(636, "Final "), (637, "status.")] {
        lines.push(wire_line(
            seq,
            1798266384900 + seq,
            "from_agent",
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "ses_x",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                        "content": {"type": "text", "text": chunk}
                    }
                }
            }),
        ));
    }
    lines.push(wire_line(
        638,
        1798266385600,
        "from_agent",
        json!({"jsonrpc": "2.0", "id": 2, "result": {"stopReason": "end_turn"}}),
    ));
    std::fs::write(&journal_path, lines.join("\n") + "\n").unwrap();

    let finished = engine.page(RUN, None, None).await;
    assert_eq!(finished.in_progress, None);
    let summary: Vec<String> = finished
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            Kind::Message(msg) if msg.role == CoordinatorChatMessageRole::Coordinator => {
                Some(format!("msg:{}", msg.text))
            }
            Kind::ToolCall(call) => Some(format!("tool:{}", call.tool_call_id)),
            Kind::Thought(thought) => Some(format!("thought:{}", thought.text)),
            _ => None,
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            "msg:` field.\n- Targeted Bazel tests passed; all required Buildkite checks are green.\n- No findings\n  kept indentation".to_owned(),
            "tool:call-between".to_owned(),
            "msg:Final status.".to_owned(),
        ]
    );
}

#[tokio::test]
async fn blank_parts_show_nothing_and_thoughts_precede_messages_and_tools_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("acp-journal.jsonl");
    let lines = [
        wire_line(
            1,
            1_000,
            "to_agent",
            json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/ws"}}),
        ),
        wire_line(
            2,
            1_005,
            "from_agent",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "ses_y"}}),
        ),
        wire_line(
            3,
            1_010,
            "to_agent",
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {"sessionId": "ses_y", "prompt": [{"type": "text", "text": "Start task."}]}}),
        ),
        // Whitespace-only thought and two-newline blank messages must show nothing while streaming or after flush.
        wire_line(
            4,
            1_020,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_thought_chunk", "messageId": "t_blank", "content": {"type": "text", "text": "\n\n"}}}}),
        ),
        wire_line(
            5,
            1_025,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m_blank", "content": {"type": "text", "text": "\n"}}}}),
        ),
        wire_line(
            6,
            1_026,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m_blank", "content": {"type": "text", "text": "\n"}}}}),
        ),
    ];
    std::fs::write(&journal_path, lines.join("\n") + "\n").unwrap();

    let mut live_source = source(dir.path());
    live_source.live = true;
    let live_view = whole(live_source).await;
    assert_eq!(
        live_view.in_progress, None,
        "blank chunks must not appear as in-progress prose"
    );
    assert!(
        !live_view.items.iter().any(|item| {
            matches!(&item.kind, Kind::Thought(_))
                || matches!(&item.kind, Kind::Message(m) if m.role == CoordinatorChatMessageRole::Coordinator)
        }),
        "blank chunks must not create thought or coordinator message items: {:?}",
        live_view.items
    );

    // Append encrypted-reasoning step (no thought chunk, text + tool call) followed by
    // a readable-reasoning step (thought + text + tool call).
    let mut full = lines.to_vec();
    full.extend([
        wire_line(
            7,
            1_030,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m_step1", "content": {"type": "text", "text": "Inspecting driver config."}}}}),
        ),
        wire_line(
            8,
            1_035,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "tool_call", "toolCallId": "call-step1", "title": "read", "kind": "read", "status": "completed", "rawInput": {"filePath": "/ws/config.rs"}}}}),
        ),
        wire_line(
            9,
            1_040,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_thought_chunk", "messageId": "t_step2", "content": {"type": "text", "text": "Config checked; "} }}}),
        ),
        wire_line(
            10,
            1_041,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_thought_chunk", "messageId": "t_step2", "content": {"type": "text", "text": "running tests."}}}}),
        ),
        wire_line(
            11,
            1_045,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m_step2", "content": {"type": "text", "text": "Running targeted tests."}}}}),
        ),
        wire_line(
            12,
            1_050,
            "from_agent",
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_y", "update": {"sessionUpdate": "tool_call", "toolCallId": "call-step2", "title": "bash", "kind": "execute", "status": "completed", "rawInput": {"command": "bazel test //..."}}}}),
        ),
        wire_line(
            13,
            1_060,
            "from_agent",
            json!({"jsonrpc": "2.0", "id": 2, "result": {"stopReason": "end_turn"}}),
        ),
    ]);
    std::fs::write(&journal_path, full.join("\n") + "\n").unwrap();

    let view = whole(source(dir.path())).await;
    let ordered: Vec<String> = view
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            Kind::Thought(t) => Some(format!("thought:{}", t.text)),
            Kind::Message(m) if m.role == CoordinatorChatMessageRole::Coordinator => Some(format!("msg:{}", m.text)),
            Kind::ToolCall(c) => Some(format!("tool:{}", c.tool_call_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        ordered,
        vec![
            "msg:Inspecting driver config.".to_owned(),
            "tool:call-step1".to_owned(),
            "thought:Config checked; running tests.".to_owned(),
            "msg:Running targeted tests.".to_owned(),
            "tool:call-step2".to_owned(),
        ]
    );
}
