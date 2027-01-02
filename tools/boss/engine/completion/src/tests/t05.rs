//! Split out of `completion.rs`'s `#[cfg(test)] mod tests`.
//! Test functions only; shared fixtures, stubs, and helpers live
//! in the parent [`super`] module (`completion/tests.rs`).
//!
//! Covers the driver-terminal-error gate in `on_stop_inner`: a codex
//! rollout `task_complete` carrying a non-null `error` must fail the
//! execution, release its cube lease, file an attention item naming the
//! provider's error text, and never queue a nudge probe — instead of being
//! read as a clean turn boundary and re-prompting a process that has
//! already exited.

use super::*;

use crate::driver::{AgentDriver, CodexDriver, ProgressSessionConfig, ProgressStreamSource, TurnEnd};
use serde_json::json;

/// Drive a codex rollout `task_complete` envelope through the real
/// `CodexDriver` progress-session normalizer and its `turn_boundary`
/// resolution, exactly as the engine's JSONL ingress does — so this test
/// exercises the adapter, not a hand-built `TurnEnd`.
fn codex_task_complete_turn_end(task_complete_payload: serde_json::Value) -> TurnEnd {
    let driver = CodexDriver::default();
    let mut session = driver
        .progress_session(&ProgressSessionConfig {
            source: ProgressStreamSource::AgentJsonlFile,
            ..Default::default()
        })
        .expect("CodexDriver declares a rollout AgentJsonlFile progress session");

    session
        .normalize_progress_events(&json!({
            "type": "session_meta",
            "payload": {"id": "thread-1"},
        }))
        .expect("session_meta must normalize");

    let events = session
        .normalize_progress_events(&json!({
            "type": "event_msg",
            "payload": task_complete_payload,
        }))
        .expect("task_complete must normalize");
    let stop_event = events
        .last()
        .cloned()
        .expect("task_complete must yield at least a Stop event");

    driver
        .turn_boundary(&stop_event)
        .expect("a Stop event must always resolve to a turn boundary")
}

/// The exact incident shape: `task_complete` with `last_agent_message: null`
/// and a non-null `error` carrying the provider's own diagnostic.
fn fatal_task_complete_payload() -> serde_json::Value {
    json!({
        "type": "task_complete",
        "turn_id": "019faec4-b59d-7210-84d8-21e3e0144a63",
        "last_agent_message": null,
        "error": {
            "message": "{\"type\":\"error\",\"status\":400,\"code\":\"bad_request\"}",
            "codex_error_info": "other",
        },
    })
}

#[test]
fn codex_task_complete_error_yields_other_turn_end() {
    let turn_end = codex_task_complete_turn_end(fatal_task_complete_payload());
    assert_eq!(
        turn_end.reason,
        boss_protocol::StopReason::Other,
        "a task_complete carrying a non-null error must surface as an unrecoverable-error turn \
         boundary, not a clean completion",
    );
}

/// A clean `task_complete` (no `error` field at all) must still produce an
/// ordinary successful turn boundary — the fatal-error gate must not
/// misfire on the common case.
#[test]
fn codex_task_complete_clean_yields_completed_turn_end() {
    let turn_end = codex_task_complete_turn_end(json!({
        "type": "task_complete",
        "turn_id": "turn-clean-1",
        "last_agent_message": "All done — opened the PR.",
    }));
    assert_eq!(turn_end.reason, boss_protocol::StopReason::Completed);
}

/// End-to-end: feed the adapter-produced `TurnEnd` for a fatal codex error
/// into `on_stop_with_turn_end` and assert every piece of the fix — the
/// execution ends `failed` (not left `running`/`waiting_human`), the cube
/// lease is released, an attention item names the provider's error text,
/// and no nudge probe is ever queued.
#[tokio::test]
async fn driver_terminal_error_fails_execution_releases_lease_and_skips_nudge() {
    let workspace = tempdir().unwrap();
    // No ReviewResult artifact/transcript written — mirrors the incident,
    // where the worker died before producing anything. Absent the fix, this
    // is exactly the shape that fell into the `pr_review` re-prompt loop.
    let (_dir, db, _product_id, chore_id, pr_review_exec_id, _pr_url) = pr_review_exec_fixture(workspace.path(), None);

    // The attention detail is recovered from the run's transcript, read
    // through the run's own driver (see `driver_transcript::driver_for_execution`).
    // A `pr_review` execution always dispatches on the review pool
    // (`pr_review_exec_fixture`'s fixed `"review-worker-1"` worker id), which
    // always runs Claude regardless of the producing chore's own `driver`
    // column (`coordinator::pool_dispatch_policy_for_worker_id`) — so the
    // reviewer's transcript is Claude-shaped, not a raw codex rollout, and
    // that is the dialect this fixture's transcript must be written in for
    // the read path to recover the diagnostic. (`codex_task_complete_turn_end`
    // below still exercises `CodexDriver`'s own rollout normalizer directly,
    // independent of which driver reads this stored transcript — that proves
    // the adapter, this proves the Stop-boundary read.)
    let transcript_path = workspace.path().join(format!("transcript-{pr_review_exec_id}.jsonl"));
    let transcript_jsonl = format!(
        "{}\n",
        json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "text",
                    "text": "Fatal error: {\"type\":\"error\",\"status\":400,\"code\":\"bad_request\"} (other)",
                }],
            },
        }),
    );
    std::fs::write(&transcript_path, transcript_jsonl).unwrap();
    db.set_run_transcript_path_if_unset(&pr_review_exec_id, transcript_path.to_str().unwrap())
        .unwrap();

    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));

    let turn_end = codex_task_complete_turn_end(fatal_task_complete_payload());
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&pr_review_exec_id, Some(&turn_end))
        .await;

    let detail = match &outcome {
        StopOutcome::DriverTerminalError { detail } => detail.clone(),
        other => panic!("expected DriverTerminalError, got {other:?}"),
    };
    assert!(
        detail.contains("400") || detail.contains("other"),
        "attention detail must name the provider's own diagnostic; got: {detail}",
    );

    let execution = db.get_execution(&pr_review_exec_id).unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Failed,
        "a driver-reported fatal error must fail the execution, not leave it running",
    );

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let run = records
        .runs
        .iter()
        .find(|r| r.execution_id == pr_review_exec_id)
        .unwrap();
    assert!(
        run.execution_error_text
            .as_deref()
            .unwrap()
            .starts_with("driver reported terminal error: ")
    );
    assert!(run.execution_error_text.as_deref().unwrap().contains(&detail));

    assert_eq!(
        harness.cube.release_calls.lock().await.as_slice(),
        &["lease-review-1".to_owned()],
        "the cube lease must be released, not leaked",
    );

    let attentions = db.list_attention_items(&pr_review_exec_id).unwrap();
    assert!(
        attentions
            .iter()
            .any(|i| i.kind == DRIVER_TERMINAL_ERROR_ATTENTION_KIND && i.body_markdown.contains(&detail)),
        "an attention item naming the provider error text must be filed; got {attentions:?}",
    );

    assert!(
        harness.probes.snapshot().is_empty(),
        "no nudge probe may be queued for a driver-reported fatal error; got {:?}",
        harness.probes.snapshot(),
    );

    // The producing task must not have silently advanced to in_review —
    // failing the reviewer execution is not the same as completing review.
    let item = db.get_work_item(&chore_id).unwrap();
    let task = match item {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_ne!(task.status, TaskStatus::InReview);
}

/// The companion clean-path proof: a `task_complete` with no error still
/// goes through the ordinary `pr_review` finalizer (re-prompting for a
/// missing `ReviewResult`, in this fixture) rather than being treated as a
/// driver-reported failure.
#[tokio::test]
async fn clean_stop_does_not_take_the_driver_terminal_error_path() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _chore_id_unused, _chore_id, pr_review_exec_id, _pr_url) =
        pr_review_exec_fixture(workspace.path(), None);

    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));

    let turn_end = codex_task_complete_turn_end(json!({
        "type": "task_complete",
        "turn_id": "turn-clean-2",
        "last_agent_message": "All done.",
    }));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&pr_review_exec_id, Some(&turn_end))
        .await;

    assert!(
        matches!(outcome, StopOutcome::ReviewPassAwaitingResult),
        "a clean turn boundary must fall through to the normal pr_review finalizer; got {outcome:?}",
    );
    let execution = db.get_execution(&pr_review_exec_id).unwrap();
    assert_ne!(execution.status, ExecutionStatus::Failed);
    assert!(harness.cube.release_calls.lock().await.is_empty());
}

fn other_turn_end() -> TurnEnd {
    TurnEnd {
        session_id: "sess-fatal".to_owned(),
        reason: boss_protocol::StopReason::Other,
        continuation: false,
    }
}

/// Captured from a production agy 1.5.20 run on 2026-11-30 (`control/agy.log`).
const AGY_QUOTA_INCIDENT_LOG: &str = "E1130 20:29:08.193734 errorreport.go:282] agent executor error: generating and executing: RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 52h32m50s.\nI1130 20:29:09.140843 common.go:489] Terminal gone, shutting down\n";

struct AgyHomesEnv {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

impl AgyHomesEnv {
    fn set(path: &std::path::Path) -> Self {
        let lock = crate::driver::agy::AGY_HOMES_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prior = std::env::var_os(crate::driver::agy::AGY_HOMES_ROOT_ENV);
        // SAFETY: serialised by AGY_HOMES_ENV_TEST_LOCK.
        unsafe {
            std::env::set_var(crate::driver::agy::AGY_HOMES_ROOT_ENV, path.as_os_str());
        }
        Self { _lock: lock, prior }
    }
}

impl Drop for AgyHomesEnv {
    fn drop(&mut self) {
        match &self.prior {
            Some(value) => unsafe {
                std::env::set_var(crate::driver::agy::AGY_HOMES_ROOT_ENV, value);
            },
            None => unsafe {
                std::env::remove_var(crate::driver::agy::AGY_HOMES_ROOT_ENV);
            },
        }
    }
}

fn write_agy_log(homes: &std::path::Path, run_id: &str, body: &str) {
    let control = homes.join(run_id).join("control");
    std::fs::create_dir_all(&control).unwrap();
    std::fs::write(control.join("agy.log"), body).unwrap();
}

#[tokio::test]
async fn fatal_agy_stop_empty_transcript_records_agy_log_error() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();
    write_agy_log(homes.path(), &exec_id, AGY_QUOTA_INCIDENT_LOG);

    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
        .await;
    let detail = match &outcome {
        StopOutcome::ProviderLimitRequeued { detail } => detail.clone(),
        other => panic!("expected ProviderLimitRequeued, got {other:?}"),
    };
    assert!(
        detail.contains("Individual quota reached"),
        "fatal agy stop with an empty transcript must record the log error; got {detail}"
    );
    assert!(
        detail.contains("agy quota exhausted"),
        "quota signal must be recorded as quota exhausted, not an unrecoverable-error prefix; got {detail}"
    );
    assert!(
        !detail.starts_with("driver reported terminal error:"),
        "quota failures must not use the unrecoverable-error prefix; got {detail}"
    );
    assert!(
        !detail.contains("no diagnostic text was recovered"),
        "populated agy.log must supply the diagnostic; got {detail}"
    );

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let run = records.runs.iter().find(|r| r.execution_id == exec_id).unwrap();
    let error_text = run.execution_error_text.as_deref().unwrap();
    assert!(
        error_text.contains("agy quota exhausted") && error_text.contains("Individual quota reached"),
        "run error must name the driver and provider message; got {error_text}"
    );
    assert!(
        !error_text.starts_with("driver reported terminal error:"),
        "quota run error must not use the terminal-error prefix; got {error_text}"
    );

    let attentions = db.list_attention_items(&exec_id).unwrap();
    assert!(
        attentions.is_empty(),
        "quota rerouting must not raise blocking attention"
    );
    assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Orphaned);
    assert!(db.list_driver_exhaustion().unwrap().contains_key("agy"));
}

#[tokio::test]
async fn fatal_stop_placeholder_only_when_transcript_and_driver_log_are_empty() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();

    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
        .await;
    let detail = match &outcome {
        StopOutcome::DriverTerminalError { detail } => detail.clone(),
        other => panic!("expected DriverTerminalError, got {other:?}"),
    };
    assert!(
        detail.contains("no diagnostic text was recovered"),
        "empty transcript and empty driver log must use the no-diagnostic sentence; got {detail}"
    );
    assert!(
        detail.contains("driver's log"),
        "placeholder must mention both sources; got {detail}"
    );

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let run = records.runs.iter().find(|r| r.execution_id == exec_id).unwrap();
    assert!(
        run.execution_error_text
            .as_deref()
            .unwrap()
            .starts_with("driver reported terminal error: ")
    );
}

fn write_run_transcript(db: &WorkDb, workspace: &std::path::Path, exec_id: &str, lines: &[serde_json::Value]) {
    let path = workspace.join(format!("transcript-{exec_id}.jsonl"));
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, body).unwrap();
    db.set_run_transcript_path_if_unset(exec_id, path.to_str().unwrap())
        .unwrap();
}

fn agy_prose_row(step: u32, text: &str) -> serde_json::Value {
    json!({"step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": text})
}

async fn fatal_detail(db: &Arc<WorkDb>, exec_id: &str) -> (String, String) {
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(exec_id, Some(&other_turn_end()))
        .await;
    let detail = match outcome {
        StopOutcome::DriverTerminalError { detail } | StopOutcome::ProviderLimitRequeued { detail } => detail,
        other => panic!("expected DriverTerminalError, got {other:?}"),
    };
    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let run = records.runs.iter().find(|r| r.execution_id == exec_id).unwrap();
    (detail, run.execution_error_text.clone().unwrap())
}

#[tokio::test]
async fn fatal_agy_stop_with_prose_still_records_quota_from_the_agy_log() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[agy_prose_row(1, "Working on the change now.")],
    );
    write_agy_log(homes.path(), &exec_id, AGY_QUOTA_INCIDENT_LOG);

    let (detail, error_text) = fatal_detail(&db, &exec_id).await;
    assert!(detail.contains("agy quota exhausted"), "{detail}");
    assert!(detail.contains("Individual quota reached"), "{detail}");
    assert!(!detail.contains("Working on the change"), "{detail}");
    assert!(
        !error_text.starts_with("driver reported terminal error:"),
        "{error_text}"
    );
}

#[tokio::test]
async fn fatal_agy_stop_recovers_error_message_row_without_a_log() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[
            agy_prose_row(1, "Starting."),
            json!({"step_index": 2, "source": "MODEL", "type": "ERROR_MESSAGE", "status": "ERROR",
                "error": "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 3h."}),
        ],
    );

    let (detail, _) = fatal_detail(&db, &exec_id).await;
    assert!(detail.contains("agy quota exhausted"), "{detail}");
    assert!(detail.contains("Individual quota reached"), "{detail}");
    assert!(!detail.contains("no diagnostic text"), "{detail}");
}

#[tokio::test]
async fn fatal_non_quota_diagnostics_are_redacted_everywhere_they_are_stored() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[
            agy_prose_row(1, "Starting."),
            json!({"step_index": 2, "source": "MODEL", "type": "ERROR_MESSAGE", "status": "ERROR",
                "error": "invalid_grant for bob@example.com api_key=sk-live-abcdef123456"}),
        ],
    );
    write_agy_log(
        homes.path(),
        &exec_id,
        "E1130 20:29:08.193734 errorreport.go:282] agent executor error: invalid_argument: refresh_token=abcdef12345\n",
    );

    let (detail, error_text) = fatal_detail(&db, &exec_id).await;
    assert!(
        error_text.starts_with("driver reported terminal error: "),
        "{error_text}"
    );
    let attentions = db.list_attention_items(&exec_id).unwrap();
    let bodies: Vec<&str> = attentions.iter().map(|item| item.body_markdown.as_str()).collect();
    for leaked in ["bob@example.com", "abcdef123456", "abcdef12345"] {
        assert!(!detail.contains(leaked), "{detail}");
        assert!(!error_text.contains(leaked), "{error_text}");
        assert!(bodies.iter().all(|body| !body.contains(leaked)), "{bodies:?}");
    }
    assert!(detail.contains("invalid_grant"), "{detail}");
}

#[tokio::test]
async fn fatal_stop_prose_about_quota_does_not_make_a_non_quota_failure_quota() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[agy_prose_row(1, "The docs say: quota reached ... resets in 3h.")],
    );
    write_agy_log(
        homes.path(),
        &exec_id,
        "E1130 20:29:08.193734 errorreport.go:282] agent executor error: invalid_argument: bad request\n",
    );

    let (detail, error_text) = fatal_detail(&db, &exec_id).await;
    assert!(!detail.contains("quota exhausted"), "{detail}");
    assert!(
        error_text.starts_with("driver reported terminal error: "),
        "{error_text}"
    );
    assert!(detail.contains("invalid_argument"), "{detail}");
}

fn agy_error_row(step: u32, error: &str) -> serde_json::Value {
    json!({"step_index": step, "source": "MODEL", "type": "ERROR_MESSAGE", "status": "ERROR", "error": error})
}

async fn agy_fatal_fixture(transcript: &[serde_json::Value], log: Option<&str>) -> (String, String, Vec<String>) {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = AgyHomesEnv::set(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash", None)
        .unwrap();
    write_run_transcript(&db, workspace.path(), &exec_id, transcript);
    if let Some(log) = log {
        write_agy_log(homes.path(), &exec_id, log);
    }
    let (detail, error_text) = fatal_detail(&db, &exec_id).await;
    let bodies = db
        .list_attention_items(&exec_id)
        .unwrap()
        .into_iter()
        .map(|item| item.body_markdown)
        .collect();
    (detail, error_text, bodies)
}

#[tokio::test]
async fn fatal_agy_log_continuation_retry_after_reaches_the_classifier() {
    let (detail, error_text, bodies) = agy_fatal_fixture(
        &[agy_prose_row(1, "Working.")],
        Some(
            "E1130 20:29:08.193734 errorreport.go:282] agent executor error: rate_limit exceeded\n  Retry-After: 3600\n",
        ),
    )
    .await;
    assert!(detail.contains("agy quota exhausted"), "{detail}");
    assert!(detail.contains("resets at"), "{detail}");
    assert!(error_text.contains("resets at"), "{error_text}");
    assert!(
        bodies.is_empty(),
        "provider-limit recovery must not raise attention: {bodies:?}"
    );
}

#[tokio::test]
async fn fatal_quoted_json_credentials_are_not_stored() {
    let (detail, error_text, bodies) = agy_fatal_fixture(
        &[
            agy_prose_row(1, "Starting."),
            agy_error_row(
                2,
                r#"invalid_grant {"refresh_token":"abcdef12345","api_key":"qwertyuiop"}"#,
            ),
        ],
        None,
    )
    .await;
    for leaked in ["abcdef12345", "qwertyuiop"] {
        assert!(!detail.contains(leaked), "{detail}");
        assert!(!error_text.contains(leaked), "{error_text}");
        assert!(bodies.iter().all(|b| !b.contains(leaked)), "{bodies:?}");
    }
    assert!(detail.contains("invalid_grant"), "{detail}");
}

#[tokio::test]
async fn fatal_transcript_quota_error_beats_older_short_log_throttle() {
    let (detail, _, _) = agy_fatal_fixture(
        &[
            agy_prose_row(1, "Starting."),
            agy_error_row(2, "QUOTA_EXHAUSTED: You have exhausted your quota on this model."),
        ],
        Some(
            "E1130 20:29:08.193734 errorreport.go:282] agent executor error: Quota exceeded for metric per minute. RetryDelay: 8s\n",
        ),
    )
    .await;
    assert!(detail.contains("agy quota exhausted"), "{detail}");
    assert!(detail.contains("exhausted your quota"), "{detail}");
}

#[tokio::test]
async fn fatal_transcript_non_quota_error_beats_older_log_quota_line() {
    let (detail, error_text, _) = agy_fatal_fixture(
        &[
            agy_prose_row(1, "Starting."),
            agy_error_row(2, "invalid_argument: bad request"),
        ],
        Some("E1130 20:29:08.193734 errorreport.go:282] agent executor error: quota reached. Resets in 3h\n"),
    )
    .await;
    assert!(!detail.contains("quota exhausted"), "{detail}");
    assert!(detail.contains("invalid_argument"), "{detail}");
    assert!(
        error_text.starts_with("driver reported terminal error: "),
        "{error_text}"
    );
}

#[tokio::test]
async fn fatal_codex_usage_limit_stop_is_recorded_as_codex_quota_exhausted() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "codex", "gpt-5", None)
        .unwrap();
    let payload = json!({
        "type": "task_complete",
        "turn_id": "turn-1",
        "last_agent_message": null,
        "error": {
            "message": "You\u{2019}ve hit your usage limit. Try again later.",
            "codex_error_info": "usage_limit_exceeded",
            "resets_at": 1_900_000_000,
        },
    });
    let turn_end = codex_task_complete_turn_end(payload.clone());
    assert_eq!(turn_end.reason, boss_protocol::StopReason::Other);
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[
            json!({"type": "session_meta", "payload": {"id": "thread-1"}}),
            json!({"type": "event_msg", "payload": payload}),
        ],
    );

    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness.handler.on_stop_with_turn_end(&exec_id, Some(&turn_end)).await;
    let detail = match outcome {
        StopOutcome::ProviderLimitRequeued { detail } => detail,
        other => panic!("expected ProviderLimitRequeued, got {other:?}"),
    };
    assert!(detail.contains("codex quota exhausted"), "{detail}");
    assert!(detail.contains("resets at"), "{detail}");
}

#[tokio::test]
async fn fatal_bedrock_throttle_stop_requeues_only_while_the_concurrency_cap_is_on() {
    for cap_enabled in [true, false] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _product, _chore, exec_id) = fixture(workspace.path());
        db.set_bedrock_concurrency_cap(cap_enabled).unwrap();
        db.record_execution_launch_config(&exec_id, boss_protocol::DRIVER_SLUG_BEDROCK, "model", None)
            .unwrap();
        write_run_transcript(
            &db,
            workspace.path(),
            &exec_id,
            &[json!({
                "type": "assistant",
                "isApiErrorMessage": true,
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "API Error: ThrottlingException: Too many requests"}],
                },
            })],
        );

        let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let outcome = harness
            .handler
            .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
            .await;
        if cap_enabled {
            assert!(
                matches!(outcome, StopOutcome::ProviderLimitRequeued { .. }),
                "{outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, StopOutcome::DriverTerminalError { .. }),
                "{outcome:?}"
            );
        }
    }
}

#[tokio::test]
async fn fatal_pinned_bedrock_throttle_stop_escalates_at_retry_budget() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, chore, exec_id) = fixture(workspace.path());
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'bedrock' WHERE id = ?1", [&chore])
        .unwrap();
    db.set_bedrock_concurrency_cap(true).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET transient_failure_count=3 WHERE id=?1",
            [&exec_id],
        )
        .unwrap();
    db.record_execution_launch_config(&exec_id, boss_protocol::DRIVER_SLUG_BEDROCK, "model", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "API Error: ThrottlingException: Too many requests"}],
            },
        })],
    );

    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
        .await;
    assert!(
        matches!(outcome, StopOutcome::DriverTerminalError { .. }),
        "{outcome:?}"
    );
    let execution = db.get_execution(&exec_id).unwrap();
    assert_eq!(execution.status, boss_protocol::ExecutionStatus::Failed);
    assert!(
        db.list_executions(Some(&execution.work_item_id))
            .unwrap()
            .iter()
            .all(|e| e.status.is_terminal())
    );
    assert!(
        db.list_attention_items_for_work_item(&execution.work_item_id)
            .unwrap()
            .iter()
            .any(|a| a.kind == "worker_recovery_exhausted")
    );
}

#[tokio::test]
async fn every_provider_quota_fixture_requeues_with_unchanged_retry_counters() {
    for (slug, text) in [
        (
            "agy",
            "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h51m2s.",
        ),
        ("claude", "Usage limit reached · resets in 2h"),
        ("codex", "You've hit your usage limit. Try again at 9:00 PM"),
        ("grok", "error=rate_limit errorDetails=You hit your weekly limit."),
    ] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _product, chore, exec_id) = fixture(workspace.path());
        db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25))
            .unwrap();
        let registry = crate::driver::DriverRegistry::default();
        let driver = registry.get(slug).unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let signal = driver.extract_provider_limit(text, now).unwrap();
        let execution = db.get_execution(&exec_id).unwrap();
        let recovered = crate::stop::RecoveredFatalDriverDetail::builder()
            .detail(crate::driver::format_quota_terminal_detail(slug, &signal))
            .raw(text)
            .signal(signal)
            .driver_name(slug)
            .now_epoch_s(now)
            .had_diagnostic(true)
            .build();
        let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        assert!(matches!(
            harness.handler.finalize_provider_limited(&execution, &recovered).await,
            StopOutcome::ProviderLimitRequeued { .. }
        ));
        let successor = db
            .list_ready_executions()
            .unwrap()
            .into_iter()
            .find(|e| e.work_item_id == chore)
            .unwrap();
        assert_eq!(successor.transient_failure_count, execution.transient_failure_count);
        assert_eq!(successor.pre_start_failure_count, execution.pre_start_failure_count);
        assert_ne!(
            db.get_execution_driver_decision(&successor.id)
                .unwrap()
                .unwrap()
                .driver
                .as_deref(),
            Some(slug)
        );
        assert!(db.list_attention_items(&exec_id).unwrap().is_empty());
        assert_eq!(db.count_recent_terminal_executions(&chore, 0, None).unwrap(), 0);
    }
}

#[tokio::test]
async fn fatal_short_throttle_requeues_on_the_same_driver_without_exhaustion() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, chore, exec_id) = fixture(workspace.path());
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    db.record_execution_launch_config(&exec_id, "agy", "gemini-3.8-flash-low", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[agy_error_row(1, "Quota exceeded for metric per minute. RetryDelay: 8s")],
    );
    let observed = boss_engine_utils::epoch_time::now_epoch_secs();
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    assert!(matches!(
        harness
            .handler
            .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
            .await,
        StopOutcome::ProviderLimitRequeued { .. }
    ));
    let successor = db
        .list_executions(Some(&chore))
        .unwrap()
        .into_iter()
        .find(|e| e.id != exec_id)
        .unwrap();
    assert_eq!(successor.status, ExecutionStatus::Ready);
    assert_eq!(successor.transient_failure_count, 0);
    assert_eq!(successor.pre_start_failure_count, 0);
    assert!(successor.dispatch_not_before.as_ref().unwrap().parse::<i64>().unwrap() >= observed + 8);
    assert_eq!(
        db.get_execution_driver_decision(&successor.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("agy")
    );
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
    assert!(db.list_attention_items(&exec_id).unwrap().is_empty());
}

#[tokio::test]
async fn provider_limit_without_a_driver_name_keeps_the_terminal_error_path() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, _chore, exec_id) = fixture(workspace.path());
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let signal = crate::driver::ProviderLimitSignal {
        kind: crate::driver::ProviderLimitKind::QuotaExhausted,
        provider_message: "usage limit reached".into(),
        reset_epoch_s: Some(now + 3600),
        retry_after_secs: None,
    };
    let execution = db.get_execution(&exec_id).unwrap();
    let recovered = crate::stop::RecoveredFatalDriverDetail::builder()
        .detail("quota exhausted")
        .raw("usage limit reached")
        .signal(signal)
        .now_epoch_s(now)
        .had_diagnostic(true)
        .build();
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    assert!(matches!(
        harness.handler.finalize_provider_limited(&execution, &recovered).await,
        StopOutcome::DriverTerminalError { .. }
    ));
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
    assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn three_quota_stops_on_one_item_never_charge_churn_or_retries() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, chore, mut exec_id) = fixture(workspace.path());
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25))
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET transient_failure_count=2, pre_start_failure_count=1 WHERE id=?1",
            [&exec_id],
        )
        .unwrap();
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    for _ in 0..3 {
        let execution = db.get_execution(&exec_id).unwrap();
        let signal = crate::driver::ProviderLimitSignal {
            kind: crate::driver::ProviderLimitKind::QuotaExhausted,
            provider_message: "usage limit reached".into(),
            reset_epoch_s: Some(now + 3600),
            retry_after_secs: None,
        };
        let recovered = crate::stop::RecoveredFatalDriverDetail::builder()
            .detail(crate::driver::format_quota_terminal_detail("claude", &signal))
            .raw("usage limit reached")
            .signal(signal)
            .driver_name("claude")
            .now_epoch_s(now)
            .had_diagnostic(true)
            .build();
        assert!(matches!(
            harness.handler.finalize_provider_limited(&execution, &recovered).await,
            StopOutcome::ProviderLimitRequeued { .. }
        ));
        let successor = db
            .list_executions(Some(&chore))
            .unwrap()
            .into_iter()
            .find(|execution| execution.id != exec_id && execution.status == ExecutionStatus::Ready)
            .unwrap();
        assert_eq!(successor.transient_failure_count, 2);
        assert_eq!(successor.pre_start_failure_count, 1);
        assert!(db.list_attention_items(&exec_id).unwrap().is_empty());
        exec_id = successor.id;
    }
    assert_eq!(db.count_recent_terminal_executions(&chore, 0, None).unwrap(), 0);
    assert!(db.list_attention_items_for_work_item(&chore).unwrap().is_empty());
}

#[tokio::test]
async fn a_progression_quota_stop_records_exhaustion_and_fails_the_run_without_a_successor() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, chore, exec_id) = fixture_running(workspace.path());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
            [&exec_id],
        )
        .unwrap();
    db.record_execution_launch_config(&exec_id, "claude", "claude-opus-4-7", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Usage limit reached · resets in 2h"}]
            }
        })],
    );
    let before = match db.get_work_item(&chore).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => (task.status.clone(), task.pr_url.clone()),
        other => panic!("expected a chore, got {other:?}"),
    };
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
        .await;
    assert!(matches!(outcome, StopOutcome::Progression), "got {outcome:?}");
    assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Failed);
    assert!(db.list_driver_exhaustion().unwrap().contains_key("claude"));
    assert_eq!(
        db.list_executions(Some(&chore))
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == ExecutionKind::Progression)
            .count(),
        1
    );
    let after = match db.get_work_item(&chore).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => (task.status.clone(), task.pr_url.clone()),
        other => panic!("expected a chore, got {other:?}"),
    };
    assert_eq!(after, before, "the item is unchanged");
}

#[tokio::test]
async fn a_progression_short_rate_limit_stop_does_not_record_exhaustion() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, chore, exec_id) = fixture_running(workspace.path());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
            [&exec_id],
        )
        .unwrap();
    db.record_execution_launch_config(&exec_id, "claude", "claude-opus-4-7", None)
        .unwrap();
    write_run_transcript(
        &db,
        workspace.path(),
        &exec_id,
        &[json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "rate_limit_error: too many requests. Retry-After: 8s"}]
            }
        })],
    );
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
        .await;
    assert!(matches!(outcome, StopOutcome::Progression), "got {outcome:?}");
    assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Failed);
    assert!(
        db.list_driver_exhaustion().unwrap().is_empty(),
        "a short throttle on a progression run must not exhaust the driver"
    );
    assert_eq!(
        db.list_executions(Some(&chore))
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == ExecutionKind::Progression)
            .count(),
        1
    );
}

#[tokio::test]
async fn provider_limit_on_a_batch_member_tears_the_worker_down() {
    let workspace = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id.clone(), "batch member quota stop");
    let crate::work::ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(
            crate::work::ReviewBatchCreateInput::builder()
                .cycle_root_id(&root.id)
                .base_sha("base-sha")
                .classification(
                    boss_protocol::ReviewClassification::builder()
                        .changed_files(vec!["tools/boss/engine/completion/src/no_op.rs".to_owned()])
                        .complexity_flags(vec![])
                        .has_production_code(true)
                        .metadata_missing(vec![])
                        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                        .profile(boss_protocol::ReviewProfile::Light)
                        .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                        .additions(8)
                        .deletions(1)
                        .build(),
                )
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected a new review batch");
    };
    let member = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.requested_driver == "codex")
        .unwrap();
    let execution_id = member.execution_id.clone().unwrap();
    let (execution, _run) = db
        .start_execution_run(
            &execution_id,
            "review-worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    crate::test_support::preserve_test_workspace(&db, &execution.id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let signal = crate::driver::ProviderLimitSignal {
        kind: crate::driver::ProviderLimitKind::QuotaExhausted,
        provider_message: "usage limit reached".into(),
        reset_epoch_s: Some(now + 3600),
        retry_after_secs: None,
    };
    let recovered = crate::stop::RecoveredFatalDriverDetail::builder()
        .detail(crate::driver::format_quota_terminal_detail("codex", &signal))
        .raw("usage limit reached")
        .signal(signal)
        .driver_name("codex")
        .now_epoch_s(now)
        .had_diagnostic(true)
        .build();
    let TestHarness {
        handler,
        cube,
        pane,
        publisher,
        ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    assert!(matches!(
        handler.finalize_provider_limited(&execution, &recovered).await,
        StopOutcome::ProviderLimitRequeued { .. }
    ));
    assert_eq!(
        pane.calls.lock().await.as_slice(),
        [execution.id.as_str()],
        "a quota Stop on a batch member must release the pane"
    );
    assert_eq!(
        cube.release_calls.lock().await.as_slice(),
        ["lease-1"],
        "a quota Stop on a batch member must release the cube lease"
    );
    assert_eq!(
        db.get_execution(&execution.id).unwrap().status,
        ExecutionStatus::Orphaned
    );
    let published = publisher.publish_calls.lock().await.clone();
    assert!(
        published.iter().any(|(id, _, status, reason)| {
            id == &execution.id && status == "orphaned" && reason == "provider_limit_requeued"
        }),
        "orphaned status must be published; got {published:?}"
    );
}

#[tokio::test]
async fn read_final_triage_message_uses_recorded_launch_stamp_over_live_policy() {
    let (_dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "stamped triage");
    let execution = create_ready_chore_execution(&db, &chore.id);
    db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.record_execution_launch_config(&execution.id, "codex", "gpt-5.5-codex", None)
        .unwrap();

    let codex_rollout = format!(
        "{}\n{}\n",
        json!({"timestamp": "2026-07-27T00:00:00Z", "type": "session_meta", "payload": {"id": "s1"}}),
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "recovered via recorded codex stamp"}],
            }
        })
    );
    let transcript_dir = tempdir().unwrap();
    let transcript_path = transcript_dir.path().join("codex-rollout.jsonl");
    std::fs::write(&transcript_path, &codex_rollout).unwrap();
    db.set_run_transcript_path_if_unset(&execution.id, transcript_path.to_str().unwrap())
        .unwrap();

    let live = crate::driver_transcript::driver_for_execution(&db, &execution.id).unwrap();
    assert_eq!(live.descriptor().name, "claude");

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let (driver, transcript) = handler.read_final_triage_message_with_driver(&execution.id).await;
    assert_eq!(driver.as_deref().map(|d| d.descriptor().name), Some("codex"));
    assert_eq!(
        transcript.into_message().as_deref(),
        Some("recovered via recorded codex stamp"),
    );

    // Guard-only stamp beats live `codex` policy: Codex rollout is not normalized
    // as Codex, while canonical assistant text still recovers.
    let guard_chore = create_test_chore(&db, &product.id, "guard-only stamped triage");
    db.update_work_item(
        &guard_chore.id,
        crate::work::WorkItemPatch {
            driver: Some("codex".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let guard_exec = create_ready_chore_execution(&db, &guard_chore.id);
    db.start_execution_run(&guard_exec.id, "worker-1", "mono", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    db.record_execution_launch_config(&guard_exec.id, "kiro", "claude-sonnet-5.5", None)
        .unwrap();
    let guard_path = transcript_dir.path().join("kiro-transcript.jsonl");
    std::fs::write(&guard_path, &codex_rollout).unwrap();
    db.set_run_transcript_path_if_unset(&guard_exec.id, guard_path.to_str().unwrap())
        .unwrap();

    let (guard_driver, guard_transcript) = handler.read_final_triage_message_with_driver(&guard_exec.id).await;
    assert_eq!(guard_driver.as_deref().map(|d| d.descriptor().name), Some("kiro"));
    assert!(guard_transcript.into_message().is_none());

    std::fs::write(
        &guard_path,
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "message": {"content": [{"type": "text", "text": "guard-only retained text"}]}
            })
        ),
    )
    .unwrap();
    let (guard_driver, guard_transcript) = handler.read_final_triage_message_with_driver(&guard_exec.id).await;
    assert_eq!(guard_driver.as_deref().map(|d| d.descriptor().name), Some("kiro"));
    assert_eq!(
        guard_transcript.into_message().as_deref(),
        Some("guard-only retained text"),
    );

    // Missing execution still reports NoPath without panicking.
    let (_, missing) = handler.read_final_triage_message_with_driver("exec_missing").await;
    assert!(matches!(missing, crate::TriageTranscript::NoPath));
}

#[tokio::test]
async fn read_transcript_for_fatal_recovery_refuses_unregistered_launch_stamp() {
    let (_dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "unknown stamp fatal recovery");
    db.update_work_item(
        &chore.id,
        crate::work::WorkItemPatch {
            driver: Some("codex".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.record_execution_launch_config(&execution.id, "not-a-registered-driver", "gpt-5.5-codex", None)
        .unwrap();

    let transcript_dir = tempdir().unwrap();
    let transcript_path = transcript_dir.path().join("codex-rollout.jsonl");
    std::fs::write(
        &transcript_path,
        format!(
            "{}\n{}\n",
            json!({"timestamp": "2026-07-27T00:00:00Z", "type": "session_meta", "payload": {"id": "s2"}}),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "must not normalize via live codex fallback"}],
                }
            })
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&execution.id, transcript_path.to_str().unwrap())
        .unwrap();

    let live = crate::driver_transcript::driver_for_execution(&db, &execution.id).unwrap();
    assert_eq!(live.descriptor().name, "codex");

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let view = handler.read_transcript_for_fatal_recovery(&execution.id).await;
    assert!(
        view.driver.is_none(),
        "unregistered launch stamp must not fall back to live policy",
    );
    assert!(view.assistant_turns.is_empty());
}

#[tokio::test]
async fn fatal_kiro_credit_throttle_uses_429_headline_and_records_driver_hold() {
    let workspace = tempdir().unwrap();
    let homes = tempdir().unwrap();
    let _env = crate::driver::test_support::kiro_homes_override(homes.path());
    let (_dir, db, _product_id, _chore_id, exec_id) = fixture(workspace.path());
    db.record_execution_launch_config(&exec_id, "kiro", "claude-sonnet-5.5", None)
        .unwrap();
    let logs = homes.path().join(&exec_id).join("kiro-home/logs/session");
    std::fs::create_dir_all(&logs).unwrap();
    let log = [
        json!({"level":"warn", "message":"[ACPEventAdapter] warning"}),
        json!({"level":"warn", "message":"hooks.trigger.sessionEndSemanticsChanged"}),
        json!({"level":"error", "message":"HTTP 429 ThrottlingException: ClientThrottleError: Too many requests", "reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED", "retryAfterHintMs":3600000}),
    ].map(|row| row.to_string()).join("\n");
    std::fs::write(logs.join("kiro.log"), log).unwrap();
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness
        .handler
        .on_stop_with_turn_end(&exec_id, Some(&other_turn_end()))
        .await;
    assert!(
        matches!(outcome, StopOutcome::ProviderLimitRequeued { .. }),
        "{outcome:?}"
    );
    let error = db.get_execution(&exec_id).unwrap().last_error.unwrap();
    assert!(
        error.starts_with("Requeued after kiro provider limit: kiro quota exhausted:"),
        "{error}"
    );
    assert!(error.contains("HTTP 429"), "{error}");
    assert!(!error.contains("ACPEventAdapter"), "{error}");
    assert!(!error.contains("sessionEndSemanticsChanged"), "{error}");
    let exhaustion = db.list_driver_exhaustion().unwrap();
    assert_eq!(
        exhaustion["kiro"].until_epoch_s,
        exhaustion["kiro"].last_seen_epoch_s.unwrap() + 3600
    );
}
