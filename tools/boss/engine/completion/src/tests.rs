//! Unit tests for `completion.rs`, split out of the former inline
//! `#[cfg(test)] mod tests`. This module holds the shared fixtures,
//! stub implementations, and helper constructors; the individual test
//! functions live in the `t01`..`tNN` submodules.

use boss_work_db::WorkDbTestCreators;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tempfile::{TempDir, tempdir};
use tokio::sync::Mutex;

use super::*;
use crate::background_children::BackgroundActivityProbe;
use crate::nudge_breaker::MIN_RENUDGE_INTERVAL;
use crate::test_support::*;
use boss_host_execution::types::{CubeRepoSummary, CubeWorkspaceStatus};

#[cfg(test)]
use crate::work::{ANSWER_AGENT_RUN_STATUS_FAILED, THREAD_ENTRY_KIND_ANSWER, WorkItem};
use crate::work::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, FakePrStateChecker, PrOpenState, WorkDb,
};
use boss_observation_contracts::{MergeProbe, PrLifecycleProbe, PrLifecycleState};

::boss_completion_fixture_recipes::stub_pr_detector!();
::boss_completion_fixture_recipes::stub_workspace_diff_verifier!();
::boss_completion_fixture_recipes::stub_branch_verifier!();
::boss_completion_fixture_recipes::recording_probe_queuer!();
::boss_completion_fixture_recipes::recording_completion_services!();
::boss_completion_fixture_recipes::completion_test_harness!();
::boss_completion_fixture_recipes::fixed_completion_probes!();
::boss_completion_fixture_recipes::assistant_transcript_fixture!();

fn noop_collaborators() -> CompletionCollaborators {
    CompletionCollaborators::noop()
}

/// Reuse the deterministic completion providers in cross-handler integration tests.
pub(super) fn integration_handler(db: Arc<WorkDb>, pr_url: &str) -> WorkerCompletionHandler {
    TestHarness::new(db, StubPrDetector::ok(Some(pr_url))).handler
}

/// Build a WorkDb plus a chore in `waiting_human` execution state with
/// a cube lease attached — this is the state the engine is in once
/// `PaneSpawnRunner::run_execution` has returned and
/// `record_run_completion` has run.
pub fn finish_run_worker_pane_alive(db: &WorkDb, execution_id: &str, run_id: &str, result_summary: Option<&str>) {
    let execution = db.get_execution(execution_id).unwrap();
    if execution
        .workspace_path
        .as_deref()
        .is_some_and(|path| Path::new(path).is_dir())
    {
        crate::test_support::preserve_test_workspace(db, execution_id);
    }
    crate::test_support::finish_run_worker_pane_alive(db, execution_id, run_id, result_summary);
}

pub use boss_work_db::report_pr_created;

/// Turn the run into a CI remediation one on `pr_url`. Such a run cannot take a
/// new effort level, so its effort escalation files an attention item instead of
/// applying.
pub fn as_ci_remediation_run(db: &WorkDb, execution_id: &str, pr_url: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET kind = 'ci_remediation' WHERE id = ?1",
        [execution_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = ?2 WHERE id = (SELECT work_item_id FROM work_executions WHERE id = ?1)",
        [execution_id, pr_url],
    )
    .unwrap();
}

pub fn fixture(workspace_path: &Path) -> (TempDir, Arc<WorkDb>, String, String, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Detect worker stop");
    let execution = create_ready_chore_execution(&db, chore.id.clone());

    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    // Mirror PaneSpawnRunner: run is recorded as completed and the
    // execution sits in `waiting_human` with the lease still held.
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned worker pane"));

    (dir, db, product.id, chore.id, execution.id)
}

#[tokio::test]
async fn completion_without_teardown_proof_retains_workspace() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore, execution) = fixture(workspace.path());
    let pane = Arc::new(RecordingPaneReleaser::with_outcome(PaneReleaseOutcome::NoLiveWorker));
    let TestHarness { handler, cube, .. } = TestHarness::with_pane(db.clone(), StubPrDetector::ok(None), pane);
    db.complete_pane_parked_execution(&execution, "completed", None)
        .unwrap();
    handler
        .finish_worker_teardown(
            &execution,
            &chore,
            Some("lease-1"),
            Some(workspace.path()),
            "test",
            handler.begin_teardown(&execution),
        )
        .await;
    assert!(cube.release_calls.lock().await.is_empty());
    assert_eq!(
        db.get_execution(&execution).unwrap().cube_lease_id.as_deref(),
        Some("lease-1")
    );
}

/// Stand up a `question`-classified comment already `answering`, with its
/// tracking `answer_agent_runs` row (`running`) and a `running`
/// `answer_agent` execution bound to it — the state `finalize_answer_agent`
/// (called from `on_stop`) expects to find. Returns `(db, comment_id,
/// run_id, execution_id)`.
pub fn answer_agent_fixture(workspace_path: &Path) -> (TempDir, Arc<WorkDb>, String, String, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let comment = db
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_id: "pr_doc:git@github.com:spinyfin/mono.git:main:docs/design.md".into(),
            anchor: boss_protocol::CommentAnchor {
                exact: "the quoted text".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            artifact_kind: "pr_doc".into(),
            author: "human".into(),
            body: "What does this mean?".into(),
            doc_version: "v1".into(),
            plain_text_projection_version: 0,
        })
        .unwrap();
    db.set_comment_intent(&comment.id, crate::work::INTENT_QUESTION, 0.9)
        .unwrap();
    db.transition_comment_to_answering(&comment.id).unwrap();
    let run = db
        .create_answer_agent_run(
            &comment.id,
            &comment.artifact_kind,
            &comment.artifact_id,
            &comment.doc_version,
            0,
        )
        .unwrap();
    let execution = db
        .create_answer_agent_execution(&comment.id, &product.repo_remote_url.clone().unwrap())
        .unwrap();
    let (execution, _run_row) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    crate::test_support::preserve_test_workspace(&db, &execution.id);
    (dir, db, comment.id, run.id, execution.id)
}

/// Stand up a `ready` `automation_triage` execution bound to a fresh
/// automation, started and pane-parked exactly like `PaneSpawnRunner`
/// leaves a worker awaiting its Stop hook — the state
/// `finalize_automation_triage` (called from `on_stop`) expects to find.
/// Returns `(db, automation_id, execution_id)`.
pub fn automation_triage_fixture(workspace_path: &Path) -> (TempDir, Arc<WorkDb>, String, String) {
    automation_triage_fixture_dispatched_as(workspace_path, "worker-1")
}

/// Like [`automation_triage_fixture`], but lets the caller pick the run's
/// `agent_id` — so a test can dispatch the triage run on the automation pool
/// (`auto-worker-N`) instead of the main pool, to exercise lookup of the
/// allocated driver on an automation-pool slot.
pub fn automation_triage_fixture_dispatched_as(
    workspace_path: &Path,
    worker_id: &str,
) -> (TempDir, Arc<WorkDb>, String, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product(&db);
    let automation = db
        .create_automation(boss_protocol::CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Dead code".to_owned(),
            repo_remote_url: None,
            trigger: boss_protocol::AutomationTrigger::Schedule {
                cron: "0 14 * * 1-5".to_owned(),
                timezone: "America/Los_Angeles".to_owned(),
            },
            standing_instruction: "Clean up dead code.".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: Some("cli".to_owned()),
        })
        .unwrap();
    let execution = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            worker_id,
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned worker pane"));
    db.record_automation_run_and_advance(
        crate::work::AutomationFireRecord::builder()
            .automation_id(automation.id.clone())
            .scheduled_for(1_700_000_000i64)
            .started_at(1_700_000_000i64)
            .outcome(AUTOMATION_OUTCOME_FAILED_WILL_RETRY)
            .triage_execution_id(execution.id.clone())
            .next_due_at(1_700_086_400i64)
            .build(),
    )
    .unwrap();
    (dir, db, automation.id, execution.id)
}

pub fn ci_remediation_fixture(workspace_path: &Path) -> (TempDir, Arc<WorkDb>, String, String, String, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Fix CI");
    let pr_url = "https://github.com/spinyfin/mono/pull/88";
    db.update_work_item(
        &chore.id,
        crate::work::WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
    let attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product.id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: pr_url.into(),
            pr_number: 88,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_chore_blocked_ci_failure(&chore.id, pr_url, Some(&attempt.id))
        .unwrap();
    db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", "worker-1")
        .unwrap();

    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned worker pane"));
    (dir, db, product.id, chore.id, execution.id, attempt.id)
}

/// Seed a chore + execution left in `waiting_human` (the lease still
/// held), occupying cube workspace `workspace_id`. Returns
/// `(chore_id, execution_id)`. Mirrors the `fixture` lifecycle but
/// lets a test place several occupants in one workspace.
pub fn seed_workspace_occupant(
    db: &Arc<WorkDb>,
    product_id: &str,
    name: &str,
    lease: &str,
    workspace_id: &str,
    workspace_path: &str,
) -> (String, String) {
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
    let exec = create_ready_chore_execution(db, chore.id.clone());
    let (_e, run) = db
        .start_execution_run(&exec.id, "worker", "mono", lease, workspace_id, workspace_path)
        .unwrap();
    finish_run_worker_pane_alive(db, &exec.id, &run.id, Some("spawned worker pane"));
    (chore.id, exec.id)
}

/// AI #6 running-status gate: if the Stop hook fires on an
/// execution that's still in `running` status (i.e. the worker is
/// alive and racing through turns) and there's no staged URL, the
/// fallback MUST NOT fire. Pre-incident-001 it did, and the
/// per-turn firing rate against cube's shared `.jj/repo/store/git`
/// is what produced the May 14 fan-out.
/// Build a fixture left in `running` status — i.e. `start_execution_run`
/// has fired but `finish_execution_run` has not yet been called. The
/// in-cube worker pane is alive, and a `Stop` hook fires for the
/// first assistant turn before the upper layer has had a chance to
/// stamp `waiting_human`.
pub fn fixture_running(workspace_path: &Path) -> (TempDir, Arc<WorkDb>, String, String, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Running execution");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    // `start_execution_run` flips the row to `running`. Do not
    // follow up with `finish_execution_run` — we want the row to
    // stay in `running` to exercise the AI #6 gate.
    let (execution, _run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    assert_eq!(execution.status, ExecutionStatus::Running);
    crate::test_support::preserve_test_workspace(&db, &execution.id);
    (dir, db, product.id, chore.id, execution.id)
}

/// Variant of [`fixture`] that mirrors a resume bounce-back: the
/// chore already carries a `pr_url` (set by an earlier run's
/// on-Stop machinery), and the new execution has its
/// `pr_head_before` snapshot already persisted (the equivalent of
/// `on_execution_started` having run at dispatch time).
pub fn resume_fixture(
    workspace_path: &Path,
    bound_pr_url: &str,
    head_before: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String) {
    let (dir, db, product_id, chore_id, execution_id) = fixture(workspace_path);
    db.update_work_item(
        &chore_id,
        crate::work::WorkItemPatch {
            pr_url: Some(bound_pr_url.into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
    db.set_execution_pr_head_before(&execution_id, head_before).unwrap();
    (dir, db, product_id, chore_id, execution_id)
}

/// Point `work_item_id`'s driver at `slug`, so
/// `WorkDb::get_execution_driver_slug` — and therefore every driver-aware
/// read of its executions' transcripts — resolves to that driver.
pub fn set_work_item_driver(db: &WorkDb, work_item_id: &str, slug: &str) {
    db.update_work_item(
        work_item_id,
        crate::work::WorkItemPatch {
            driver: Some(slug.to_owned()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
}

/// Write a transcript for `execution_id` in the **canonical entry shape** —
/// what every driver's `normalize_transcript_entry` produces, as opposed to
/// [`write_assistant_transcript`]'s Claude-native `message` envelope — and
/// register its path.
///
/// Lets a test assert a Stop-boundary behaviour holds for *every* registered
/// driver without the test itself having to know each backend's native
/// dialect (which would just re-hardcode the per-driver knowledge the driver
/// abstraction exists to hold).
pub fn write_canonical_assistant_transcript(db: &WorkDb, workspace_path: &Path, execution_id: &str, text: &str) {
    let obj = serde_json::json!({
        "type": "assistant",
        "content": [{"type": "text", "text": text}]
    });
    let jsonl = format!("{obj}\n");
    let transcript_path = workspace_path.join(format!("transcript-{execution_id}.jsonl"));
    std::fs::write(&transcript_path, jsonl.as_bytes()).unwrap();
    db.set_run_transcript_path_if_unset(execution_id, transcript_path.to_str().unwrap())
        .unwrap();
}

/// Write a transcript for `execution_id` in Codex's **native rollout
/// dialect** — `session_meta` / `event_msg` / `response_item` envelopes, none
/// of which the Claude transcript parser recognises — and register its path.
///
/// This is the shape the engine actually finds on disk for a Codex run
/// (`work_runs.transcript_path` points at the rollout JSONL under the
/// run-private `CODEX_HOME`), so a test using it exercises the real
/// normalize-then-parse path rather than a pre-canonicalised stand-in. `text`
/// is emitted the way Codex records a final answer: as the `agent_message`
/// event and again as the assistant `response_item`.
pub fn write_codex_rollout_transcript(db: &WorkDb, workspace_path: &Path, execution_id: &str, text: &str) {
    let lines = [
        serde_json::json!({"type": "session_meta", "payload": {"id": "session-1"}}),
        serde_json::json!({"type": "event_msg", "payload": {"type": "task_started"}}),
        serde_json::json!({"type": "event_msg", "payload": {"type": "agent_message", "message": text}}),
        serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text}],
            }
        }),
    ];
    let jsonl = lines.iter().map(|line| format!("{line}\n")).collect::<String>();
    let transcript_path = workspace_path.join(format!("rollout-{execution_id}.jsonl"));
    std::fs::write(&transcript_path, jsonl.as_bytes()).unwrap();
    db.set_run_transcript_path_if_unset(execution_id, transcript_path.to_str().unwrap())
        .unwrap();
}

/// Build a revision fixture but leave `execution.pr_url` as NULL
/// (simulates an execution created before pr_url was reliably stamped).
/// The parent chore still has `pr_url` set so the chain-root lookup
/// can find it.
pub fn revision_fixture_no_execution_pr_url(
    workspace_path: &Path,
    parent_pr_url: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String) {
    use crate::work::{FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product_named(&db, "Boss-revision-chain-root-test");
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent chore");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![parent.id, parent_pr_url],
        )
        .unwrap();
    }
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Fix conflict")
                .build(),
            &checker,
        )
        .unwrap();
    // Create execution WITHOUT pr_url (simulates older dispatch path).
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .prefer_is_soft(true)
                // Intentionally omitting pr_url to test chain-root fallback.
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned revision worker pane"));
    (dir, db, product.id, revision.id, execution.id)
}

/// Build a WorkDb with a chore whose execution is `abandoned` and
/// `workspace_path` is still set (mirrors the double-spawn race where
/// exec_A is abandoned by the orphan sweep while its pane is running).
pub fn abandoned_execution_fixture() -> (TempDir, Arc<WorkDb>, String, String, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss-late.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Late PR chore");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/workspaces/mono-agent-001",
        )
        .unwrap();
    // Mirror the waiting_human state.
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned pane"));
    // Simulate orphan sweep abandoning exec_A.
    db.mark_execution_redundant(&execution.id).unwrap();
    (dir, db, product.id, chore.id, execution.id)
}

/// Build a fixture simulating a revision task whose worker has been
/// spawned and is in `waiting_human` state. The parent chore carries
/// `parent_pr_url` and the revision execution's `pr_url` is set to
/// the same URL (as the dispatcher does at create time). `head_before`
/// is stored as `pr_head_before` to simulate the snapshot taken by
/// `on_execution_started`.
pub fn revision_fixture(
    workspace_path: &Path,
    parent_pr_url: &str,
    head_before: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String) {
    use crate::work::{FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product_named(&db, "Boss-revision-test");
    // Parent chore: in_review with a bound pr_url.
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent chore");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![parent.id, parent_pr_url],
        )
        .unwrap();
    }
    // Revision task: created against the parent.
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Add missing builder derive")
                .build(),
            &checker,
        )
        .unwrap();
    // Execution: revision_implementation with pr_url = parent PR URL.
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .prefer_is_soft(true)
                .pr_url(parent_pr_url)
                .build(),
        )
        .unwrap();
    // Mirror PaneSpawnRunner: start → running (task → active), then
    // finish → waiting_human (pane spawned, engine waiting for Claude).
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned revision worker pane"));
    // Snapshot the parent PR's head SHA as `on_execution_started` does.
    db.set_execution_pr_head_before(&execution.id, head_before).unwrap();
    (dir, db, product.id, revision.id, execution.id)
}

/// Build a revision fixture (mirrors [`revision_fixture`]) whose revision
/// task was created via a conflict-resolution or CI-fix attempt, with a
/// matching `conflict_resolutions` / `ci_remediations` row recording
/// `head_sha_before` (and, for a conflict resolution, `base_sha_at_trigger`)
/// — the state [`WorkerCompletionHandler::check_pure_rebase_skip`] reads.
/// The attempt row's `revision_task_id` is stamped to the created
/// revision's id, mirroring the production producer path — the gate
/// selects its attempt row by this link, not merely "latest for the root".
///
/// `created_via` selects the attempt table: a value starting with
/// `CREATED_VIA_MERGE_CONFLICT_PREFIX` inserts a `conflict_resolutions` row
/// (with `pre_base` recorded, if given, and `base_branch` fixed to
/// `"main"`); `CREATED_VIA_CI_FIX_PREFIX` inserts a `ci_remediations` row
/// (which never records a base — `pre_base` is ignored for this case, and
/// the gate resolves the base branch live via `fetch_pr_base_ref`).
pub fn pure_rebase_revision_fixture(
    workspace_path: &Path,
    created_via: &str,
    pr_number: i64,
    head_before: &str,
    pre_base: Option<&str>,
) -> (TempDir, Arc<WorkDb>, String, String, String, String) {
    use crate::work::{CiRemediationInsertInput, ConflictResolutionInsertInput, FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product_named(&db, "Boss-pure-rebase-test");
    let parent_pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent chore");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![parent.id, parent_pr_url],
        )
        .unwrap();
    }

    let is_conflict = created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX);
    let attempt_id = if is_conflict {
        db.insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: parent.id.clone(),
            pr_url: parent_pr_url.clone(),
            pr_number,
            head_branch: "boss/exec_parent".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: pre_base.map(str::to_owned),
            head_sha_before: Some(head_before.to_owned()),
        })
        .unwrap()
        .expect("conflict_resolution insert must not be churn-guarded in a fresh fixture")
        .id
    } else if created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX) {
        db.insert_ci_remediation(CiRemediationInsertInput {
            product_id: product.id.clone(),
            work_item_id: parent.id.clone(),
            pr_url: parent_pr_url.clone(),
            pr_number,
            head_branch: "boss/exec_parent".to_owned(),
            head_sha_at_trigger: head_before.to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: "[]".to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("ci_remediation insert must not be deduped in a fresh fixture")
        .id
    } else {
        panic!("pure_rebase_revision_fixture: created_via must carry a conflict/CI-fix prefix, got {created_via:?}");
    };

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Rebase onto latest main")
                .created_via(created_via)
                .build(),
            &checker,
        )
        .unwrap();
    // Mirrors the production path (`conflict_watch::on_conflict_detected` /
    // the CI-fix equivalent): the producer stamps the soft-FK from the
    // attempt row to the `kind=revision` task it just spawned, immediately
    // after `create_revision` succeeds. `check_pure_rebase_skip` selects
    // its attempt row by this link.
    if is_conflict {
        db.set_conflict_resolution_revision_task_id(&attempt_id, &revision.id)
            .unwrap();
    } else {
        db.set_ci_remediation_revision_task_id(&attempt_id, &revision.id)
            .unwrap();
    }
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .prefer_is_soft(true)
                .pr_url(parent_pr_url.clone())
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned revision worker pane"));
    db.set_execution_pr_head_before(&execution.id, head_before).unwrap();
    (dir, db, product.id, parent.id, revision.id, execution.id)
}

pub struct FailingDescendantProbe;
impl crate::background_children::BackgroundActivityProbe for FailingDescendantProbe {
    fn live_delegated_descendant_count(&self, _execution_id: &str) -> std::result::Result<usize, String> {
        Err("synthetic process-table failure".to_owned())
    }
}

pub struct WatermarkedDescendantProbe {
    pub watermark: std::sync::Mutex<String>,
}

impl WatermarkedDescendantProbe {
    pub fn new(watermark: &str) -> Arc<Self> {
        Arc::new(Self {
            watermark: std::sync::Mutex::new(watermark.to_owned()),
        })
    }

    pub fn set_watermark(&self, watermark: &str) {
        *self.watermark.lock().expect("watermark mutex poisoned") = watermark.to_owned();
    }
}

impl crate::background_children::BackgroundActivityProbe for WatermarkedDescendantProbe {
    fn live_delegated_descendant_count(&self, _execution_id: &str) -> std::result::Result<usize, String> {
        Ok(1)
    }

    fn activity_watermark(&self, _execution_id: &str) -> Option<String> {
        Some(self.watermark.lock().expect("watermark mutex poisoned").clone())
    }
}

/// `activity_watermark` on demand: `None` simulates "no hook-only
/// evidence available right now" (e.g. a momentarily terminal or
/// re-registered live-state entry) independent of whatever
/// `live_delegated_descendant_count` reports.
pub struct ToggleWatermarkProbe {
    pub descendant_count: usize,
    pub watermark: std::sync::Mutex<Option<String>>,
}

impl ToggleWatermarkProbe {
    pub fn new(descendant_count: usize, watermark: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            descendant_count,
            watermark: std::sync::Mutex::new(watermark.map(str::to_owned)),
        })
    }

    pub fn set_watermark(&self, watermark: Option<&str>) {
        *self.watermark.lock().expect("watermark mutex poisoned") = watermark.map(str::to_owned);
    }
}

impl crate::background_children::BackgroundActivityProbe for ToggleWatermarkProbe {
    fn live_delegated_descendant_count(&self, _execution_id: &str) -> std::result::Result<usize, String> {
        Ok(self.descendant_count)
    }

    fn activity_watermark(&self, _execution_id: &str) -> Option<String> {
        self.watermark.lock().expect("watermark mutex poisoned").clone()
    }
}

/// Build a conflict-resolution revision fixture. The parent chore is
/// `blocked: merge_conflict`. A `conflict_resolutions` row is inserted
/// in `running` state (simulating an active attempt). A revision task is
/// created for the fix; a `revision_implementation` execution is left in
/// `waiting_human` with `pr_head_before = head_before` (the SHA-delta
/// snapshot). `created_via` is set to `"merge-conflict:<attempt_id>"`.
///
/// Returns `(db, product_id, parent_chore_id, revision_id, execution_id, attempt_id, pr_url)`.
#[allow(clippy::too_many_arguments)]
pub fn conflict_revision_fixture(
    workspace_path: &Path,
    parent_pr_url: &str,
    head_before: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String, String, String) {
    use crate::work::{ConflictResolutionInsertInput, FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product_named(&db, "Boss-conflict-rev-test");
    // Parent chore: blocked:merge_conflict with a bound pr_url.
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent chore");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict', \
             pr_url = ?2 WHERE id = ?1",
            rusqlite::params![parent.id, parent_pr_url],
        )
        .unwrap();
    }
    // Insert a conflict_resolutions attempt (Phase 3 style: `pending`,
    // no cube_lease_id — the fix vehicle is a revision_implementation
    // execution, not a bespoke conflict_resolution execution).
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: parent.id.clone(),
            pr_url: parent_pr_url.to_owned(),
            pr_number: 966,
            head_branch: "my-feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base_sha_1".into()),
            head_sha_before: Some(head_before.into()),
        })
        .unwrap()
        .unwrap();
    // Revision task with created_via = "merge-conflict:<attempt_id>".
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Resolve merge conflict against main")
                .created_via(format!("merge-conflict:{}", attempt.id))
                .build(),
            &checker,
        )
        .unwrap();
    // Stamp the reverse link (as conflict_watch::on_conflict_detected does).
    db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    // Execution: revision_implementation with pr_url = parent PR URL.
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .prefer_is_soft(true)
                .pr_url(parent_pr_url)
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-033",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(
        &db,
        &execution.id,
        &run.id,
        Some("spawned conflict-resolution worker pane"),
    );
    db.set_execution_pr_head_before(&execution.id, head_before).unwrap();
    (dir, db, product.id, parent.id, revision.id, execution.id, attempt.id)
}

/// Build a CI-remediation revision fixture. The parent chore is
/// `blocked: ci_failure` with a bound `pr_url`. A `ci_remediations` row
/// is inserted (`running`) carrying `failed_checks` (the JSON list of
/// checks this attempt was opened to fix). A revision task is created
/// for the fix (`created_via = "ci-fix:<attempt_id>"`) and its id stamped
/// back onto the attempt. A `revision_implementation` execution is left
/// in `waiting_human` with `pr_head_before = head` (the SHA-delta
/// snapshot, so the gate returns NoContribution on an unmoved head).
///
/// Returns `(db, product_id, parent_chore_id, revision_id, execution_id, attempt_id)`.
pub fn ci_revision_fixture(
    workspace_path: &Path,
    parent_pr_url: &str,
    head: &str,
    failed_checks: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String, String, String) {
    ci_revision_fixture_with_kind(workspace_path, parent_pr_url, head, failed_checks, "pr_branch_ci")
}

pub fn ci_revision_fixture_with_kind(
    workspace_path: &Path,
    parent_pr_url: &str,
    head: &str,
    failed_checks: &str,
    failure_kind: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String, String, String) {
    use crate::work::{FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product_named(&db, "Boss-ci-rev-test");
    let parent = create_test_chore_manual(&db, product.id.clone(), "Fix failing CI: Pull Request Description");
    db.update_work_item(
        &parent.id,
        crate::work::WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(parent_pr_url.into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
    let attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product.id.clone(),
            work_item_id: parent.id.clone(),
            pr_url: parent_pr_url.into(),
            pr_number: 440,
            head_branch: "my-feature".into(),
            head_sha_at_trigger: head.into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: failed_checks.into(),
            failure_kind: failure_kind.into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_chore_blocked_ci_failure(&parent.id, parent_pr_url, Some(&attempt.id))
        .unwrap();
    db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", "worker-1")
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Add the required PR description sections")
                .created_via(format!("ci-fix:{}", attempt.id))
                .build(),
            &checker,
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();

    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .prefer_is_soft(true)
                .pr_url(parent_pr_url)
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned CI-fix revision worker pane"));
    db.set_execution_pr_head_before(&execution.id, head).unwrap();
    (dir, db, product.id, parent.id, revision.id, execution.id, attempt.id)
}

/// Build a `PrLifecycleProbe` for an open PR with the given CI status.
pub fn ci_probe(ci: boss_observation_contracts::OpenPrCiStatus) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(String::new())
        .state(PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus {
            mergeability: boss_observation_contracts::OpenPrMergeability::Clean,
            ci,
        }))
        .labels(Vec::new())
        .review(boss_observation_contracts::PrReviewState::Unknown)
        .build()
}

pub fn failing_check(name: &str) -> boss_github::RequiredCheckFailure {
    boss_github::RequiredCheckFailure {
        job_key: None,
        name: name.to_owned(),
        conclusion: "FAILURE".to_owned(),
        target_url: String::new(),
        provider: boss_github::CiProvider::Other,
        provider_job_id: None,
    }
}

// ── No-op / trivial-diff skip gate ──────────────────────────
//
// Helper that creates a fixture with `last_reviewed_sha` already set on the
// chore (simulating a prior review cycle) and stages a PR URL, then returns
// everything needed to drive `on_stop` in a test.
pub fn noop_skip_fixture(
    workspace_path: &Path,
    last_reviewed_sha: Option<&str>,
) -> (
    TempDir,
    Arc<WorkDb>,
    String, // chore_id
    String, // execution_id
    Arc<crate::pr_url_capture::StagedPrUrlCache>,
    String, // expected_branch
) {
    const PR_URL: &str = "https://github.com/spinyfin/mono/pull/88";
    let (dir, db, _product_id, chore_id, execution_id) = fixture(workspace_path);
    if let Some(sha) = last_reviewed_sha {
        db.increment_task_review_cycle(&chore_id, Some(sha))
            .expect("failed to set last_reviewed_sha");
    }
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(&execution_id, PR_URL);
    let branch = expected_branch_name(&execution_id, &BranchNaming::BossExecPrefix, None);
    (dir, db, chore_id, execution_id, staged, branch)
}

/// Build a JSONL transcript line containing `review_result_json` in an
/// assistant message, matching the format `read_final_triage_message`
/// expects (one JSON object per line, `type=assistant`, `message.content`
/// array with a `text` block).
///
/// Uses `serde_json` for the outer object so the `text` field is properly
/// escaped regardless of what characters appear in the ReviewResult JSON.
pub fn make_review_transcript_jsonl(review_result_json: &str) -> String {
    let text = format!("Here is my automated PR review.\n\n```json\n{review_result_json}\n```");
    let obj = serde_json::json!({
        "type": "assistant",
        "message": {
            "content": [{"type": "text", "text": text}]
        }
    });
    format!("{}\n", obj)
}

/// Build a JSONL transcript line containing `review_result_json` as **bare
/// JSON** (no ` ```json ` fence). Simulates the failure mode where the
/// model emits the ReviewResult inline after prose without any code fence.
pub fn make_bare_review_transcript_jsonl(review_result_json: &str) -> String {
    let text = format!(
        "I have reviewed the PR carefully.\n\n\
         Key findings are summarised below.\n\n\
         {review_result_json}"
    );
    let obj = serde_json::json!({
        "type": "assistant",
        "message": {
            "content": [{"type": "text", "text": text}]
        }
    });
    format!("{}\n", obj)
}

/// Build a producing chore with `pr_url` already set (simulating the
/// PendingReview state that `finalize_pr_transition` writes) together with
/// a `pr_review` execution in `waiting_human` status. Optionally write a
/// JSONL transcript file and register its path so
/// `finalize_pr_review_pass` can read the `ReviewResult`.
///
/// The `review_result_json` is the raw ReviewResult JSON; it is wrapped in
/// a ` ```json ` fence by `make_review_transcript_jsonl`. Use
/// `pr_review_exec_fixture_with_jsonl` to supply a pre-built transcript
/// JSONL directly (e.g., for bare-JSON regression tests).
///
/// Returns `(db, product_id, chore_id, pr_review_exec_id, pr_url)`.
pub fn pr_review_exec_fixture(
    workspace_path: &Path,
    review_result_json: Option<&str>,
) -> (TempDir, Arc<WorkDb>, String, String, String, String) {
    let transcript_jsonl = review_result_json.map(make_review_transcript_jsonl);
    pr_review_exec_fixture_with_jsonl(workspace_path, transcript_jsonl.as_deref())
}

/// Like `pr_review_exec_fixture`, but accepts a pre-built JSONL transcript
/// string. Use this when the transcript format matters (e.g., bare JSON,
/// multi-turn) and `make_review_transcript_jsonl` does not produce the
/// desired shape.
pub fn pr_review_exec_fixture_with_jsonl(
    workspace_path: &Path,
    transcript_jsonl: Option<&str>,
) -> (TempDir, Arc<WorkDb>, String, String, String, String) {
    const PR_URL: &str = "https://github.com/spinyfin/mono/pull/88";
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());

    let product = create_test_product(&db);

    // Producing task — starts active, gets pr_url stamped so the reviewer
    // can find the PR (mirrors what finalize_pr_transition writes on
    // PendingReview).
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Implement feature X")
                .description("Feature X adds Y functionality to the pipeline.")
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &chore.id,
        crate::work::WorkItemPatch {
            pr_url: Some(PR_URL.into()),
            ..Default::default()
        },
    )
    .unwrap();

    // PrReview execution in running (reviewer pane spawned and alive, about to stop).
    // After the fix, `PaneSpawnRunner` returns `WorkerPaneAlive` for `pr_review`
    // executions so the execution stays in `running` (not `waiting_human`) while the
    // reviewer agent is working. The Stop hook transitions it to `completed` via
    // `record_worker_pr_completion`. See runner.rs `RunWaitState::WorkerPaneAlive`.
    let pr_review_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let (pr_review_exec, run) = db
        .start_execution_run(
            &pr_review_exec.id,
            "review-worker-1",
            "mono",
            "lease-review-1",
            "mono-agent-review-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    let _ = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&pr_review_exec.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Running)
                .run_status("completed")
                .result_summary("reviewer spawned")
                .build(),
        )
        .unwrap();

    crate::test_support::preserve_test_workspace(&db, &pr_review_exec.id);
    // Optionally write a pre-built JSONL transcript and register its path.
    if let Some(jsonl) = transcript_jsonl {
        let transcript_path = workspace_path.join(format!("transcript-{}.jsonl", pr_review_exec.id));
        std::fs::write(&transcript_path, jsonl.as_bytes()).unwrap();
        db.set_run_transcript_path_if_unset(&pr_review_exec.id, transcript_path.to_str().unwrap())
            .unwrap();
    }

    (dir, db, product.id, chore.id, pr_review_exec.id, PR_URL.to_owned())
}

/// Produce a minimal valid `ReviewResult` JSON with no qualifying findings
/// (medium severity only, no regressions) — the engine severity gate must
/// NOT fire for this result.
pub fn clean_review_result_json(pr_url: &str) -> String {
    serde_json::json!({
        "pr_url": pr_url,
        "head_sha": "sha_reviewed_abc123",
        "summary": "The PR looks good overall. Minor style note only.",
        "revision_warranted": false,
        "findings": [
            {
                "severity": "medium",
                "category": "readability",
                "file": "src/lib.rs",
                "title": "Minor naming nit",
                "detail": "Consider renaming `x` to `input` for clarity.",
                "confidence": "low"
            }
        ],
        "regression_check": {
            "performed": true,
            "suspected_deletions": []
        }
    })
    .to_string()
}

/// Produce a `ReviewResult` JSON with a HIGH severity correctness finding —
/// the engine severity gate fires for this result.
pub fn high_finding_review_result_json(pr_url: &str) -> String {
    serde_json::json!({
        "pr_url": pr_url,
        "head_sha": "sha_reviewed_abc123",
        "summary": "Critical correctness issue found in the PR.",
        "revision_warranted": true,
        "findings": [
            {
                "severity": "high",
                "category": "correctness",
                "file": "src/pr.rs",
                "location": "fn ensure_pr, ~L120",
                "title": "Duplicate PR case not handled",
                "detail": "The `?` on the gh call swallows the 422 — handle the duplicate-PR case explicitly.",
                "confidence": "high"
            }
        ],
        "regression_check": {
            "performed": true,
            "suspected_deletions": []
        }
    })
    .to_string()
}

// ── Tests: finalize_pr_review_pass paths ─────────────────────────────────

/// Build a `FakePrStateChecker` that always reports the PR as open — used
/// by all pr_review tests so `create_revision` doesn't shell out to `gh`.
pub fn open_pr_checker() -> Arc<dyn crate::work::PrStateChecker> {
    Arc::new(FakePrStateChecker::always(PrOpenState::Open))
}

/// Produce a `ReviewResult` JSON where `suspected_deletions` is a string
/// array — the PR#1497 shape that previously caused the serde
/// type-mismatch error "invalid type: string, expected struct ReviewFinding"
/// and silently rejected the entire review.
pub fn string_shaped_deletions_review_result_json(pr_url: &str) -> String {
    serde_json::json!({
        "pr_url": pr_url,
        "head_sha": "sha_reviewed_abc123",
        "summary": "Found a regression: config exclude rule removed without replacement.",
        "revision_warranted": true,
        "findings": [
            {
                "severity": "high",
                "category": "regression",
                "file": "CHECKS.yaml",
                "title": "Config exclude rule dropped without replacement",
                "detail": "The config_dir-scoped exclude_files rule was removed.",
                "confidence": "high"
            }
        ],
        "regression_check": {
            "performed": true,
            // Reviewer filled this with strings instead of structured objects.
            "suspected_deletions": [
                "config_dir-scoped exclude_files matching removed without replacement"
            ]
        }
    })
    .to_string()
}

/// A `ReviewResult` JSON with a single `duplication`-category finding —
/// the rec_engine motivating incident (a crate extraction left two
/// complete copies of the same module in the PR). Severity is
/// deliberately `medium`: an always-on category finding at medium
/// still mints a revision, so this also proves the forcing rule fires
/// on a revision-triggered pass, not just a first-push pass.
pub fn duplication_finding_review_result_json(pr_url: &str) -> String {
    serde_json::json!({
        "pr_url": pr_url,
        "head_sha": "sha_reviewed_1941pdt",
        "summary": "The crate extraction left the original module in place alongside the new crate.",
        "revision_warranted": true,
        "findings": [
            {
                "severity": "medium",
                "category": "duplication",
                "file": "crates/rec_engine/src/lib.rs",
                "location": "whole file",
                "title": "rec_engine duplicated across blob/ and the new crate",
                "detail": "The extraction copied rec_engine into its own crate but never removed \
                           the original copy under blob/ — the PR now ships two complete copies \
                           of the same code. Delete the blob/ copy and repoint its callers at the \
                           new crate.",
                "confidence": "high"
            }
        ],
        "regression_check": {
            "performed": true,
            "suspected_deletions": []
        }
    })
    .to_string()
}

#[cfg(test)]
mod review_guide_submission {
    use super::*;

    #[tokio::test]
    async fn review_guide_without_submission_fails_even_with_complete_codex_transcript() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let product = create_product(&db);
        let root = create_active_chore(&db, &product, "guide producer");
        let pr = "https://github.com/acme/widget/pull/9";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
                rusqlite::params![root, pr],
            )
            .unwrap();
        db.record_merge_intent(&root, pr, Some("head")).unwrap();
        let (series, comparison) = seed_review_guide_series(&db, &root);
        let attempt = db
            .create_pr_review_guide_attempt(&series, &comparison, boss_review_guide::PROMPT_VERSION)
            .unwrap();
        let execution = db.create_pr_review_guide_execution(&comparison, "acme/widget").unwrap();
        db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
            .unwrap();
        db.start_execution_run(
            &execution.id,
            "review-1",
            "mono",
            "lease-1",
            "ws-1",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        write_codex_rollout_transcript(
            &db,
            dir.path(),
            &execution.id,
            "# Guide\n## Problem\n## Implementation\n## Example\n## Review",
        );
        let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        harness.handler.on_stop(&execution.id).await;
        assert_eq!(*harness.publisher.pr_reconcile_requests.lock().await, [pr.to_owned()]);
        let attempt = db
            .pr_review_guide_attempt_for_execution(&execution.id)
            .unwrap()
            .unwrap();
        assert_eq!(attempt.status, "failed");
        assert!(
            attempt
                .error
                .unwrap()
                .contains("without submitting a guide via boss propose review-guide")
        );
        assert!(
            db.get_pr_review_guide_summary_for_root(&root)
                .unwrap()
                .unwrap()
                .readable_version_id
                .is_none()
        );
    }
}
#[cfg(test)]
mod binding_mismatch;
#[cfg(test)]
mod blocked_declarations;
#[cfg(test)]
mod ci_continuation;
#[cfg(test)]
mod ci_repair_outcomes_tests;
#[cfg(test)]
mod conflict_delivery;
#[cfg(test)]
mod declared_wait_completion;
#[cfg(test)]
mod delta_rereview;
#[cfg(test)]
mod local_teardown;
#[cfg(test)]
mod native_background_activity;
#[cfg(test)]
mod no_op_recovery;
#[cfg(test)]
mod nudge_delivery;
#[cfg(test)]
mod nudge_staged_pr;
#[cfg(test)]
mod observed_head_review;
#[cfg(test)]
mod owed_nudge;
#[cfg(test)]
mod pr_created_seam;
#[cfg(test)]
mod pr_metadata_followup;
#[cfg(test)]
mod project_plan_completion;
#[cfg(test)]
mod proposal_only_pr_reports;
#[cfg(test)]
mod recovery_authority;
#[cfg(test)]
mod review_skip_verdicts;
#[cfg(test)]
mod revision_delivery;
#[cfg(test)]
mod revision_gate_bar;
#[cfg(test)]
mod revision_review_hold;
#[cfg(test)]
mod run_done_backstop;
#[cfg(test)]
mod run_done_close;
#[cfg(test)]
mod run_done_stuck;
#[cfg(test)]
mod run_report_limit;
#[cfg(test)]
mod status_ledger;
#[cfg(test)]
mod t01;
#[cfg(test)]
mod t02;
#[cfg(test)]
mod t03;
#[cfg(test)]
mod t04;
#[cfg(test)]
mod t05;
#[cfg(test)]
mod t06;
#[cfg(test)]
mod t08;
#[cfg(test)]
mod t09;
#[cfg(test)]
mod t10;
#[cfg(test)]
mod t11;
#[cfg(test)]
mod t12;
#[cfg(test)]
mod t13;
#[cfg(test)]
mod t14;
#[cfg(test)]
mod t15;
#[cfg(test)]
mod t16;
#[cfg(test)]
mod t17;
#[cfg(test)]
mod workspace_no_op;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(test)]
use crate::work::PrSourceCaptureTrigger;

pub const SOURCE_CAPTURE_PR_URL: &str = "https://github.com/spinyfin/mono/pull/25";

#[tokio::test]
async fn finalize_pr_transition_captures_on_the_canonical_root() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_source_packet_collector(counting_source_collector(
            calls.clone(),
            source_capture_packet(SOURCE_CAPTURE_PR_URL, "base", "head"),
        ));

    let outcome = handler
        .finalize_pr_transition(
            &execution_id,
            SOURCE_CAPTURE_PR_URL.to_owned(),
            WorkerPrCompletionTarget::Done,
            "test",
        )
        .await;
    assert!(
        !matches!(outcome, StopOutcome::DbError),
        "finalize must succeed; got {outcome:?}"
    );
    wait_for_source_capture(&db, &chore_id).await;
    let capture = db
        .get_latest_pr_review_guide_source_capture(&chore_id)
        .unwrap()
        .unwrap();
    assert_eq!(capture.trigger, PrSourceCaptureTrigger::Completion.as_str());
    assert_eq!(capture.packet.head_sha, "head");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    handler
        .reconcile_review_guide_source_for_execution(
            &execution_id,
            SOURCE_CAPTURE_PR_URL,
            PrSourceCaptureTrigger::Completion,
        )
        .expect("metadata resolution is asynchronous")
        .await
        .unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "completion must reuse the complete comparison"
    );
}

/// The real completion wiring, not the reconciler in isolation: a revision
/// that moved the PR head produces exactly one incremental update attempt
/// from the published guide and broadcasts a review-guide change.
#[tokio::test]
async fn revision_completion_through_the_handler_admits_one_update_and_publishes_a_change() {
    use crate::work::{PrSourceCapturePersistOutcome, PublishReviewGuideOutcome};

    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/440";
    let (_dir, db, _product, root, _revision, execution_id, _attempt) =
        ci_revision_fixture(workspace.path(), pr_url, "published-head", "[]");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/spinyfin/mono.git' WHERE id = ?1",
            [&root],
        )
        .unwrap();
    let PrSourceCapturePersistOutcome::Stored(capture) = db
        .persist_pr_review_guide_source_capture(
            &root,
            0,
            PrSourceCaptureTrigger::Creation,
            &source_capture_packet(pr_url, "base", "published-head"),
        )
        .unwrap()
    else {
        panic!("capture");
    };
    let first = db
        .create_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id, "test")
        .unwrap();
    assert!(matches!(
        db.publish_pr_review_guide_version(&first.id, "# Published", "raw")
            .unwrap(),
        PublishReviewGuideOutcome::Published(_)
    ));

    let calls = Arc::new(AtomicUsize::new(0));
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    // The teardown-time head read is the revision's delivered head.
    let verifier = StubBranchVerifier::ok("boss/test");
    verifier.set_fresh_head_oid(Ok("revision-head".to_owned())).await;
    let handler = harness
        .handler
        .with_branch_verifier(verifier)
        .with_source_packet_collector(counting_source_collector(
            calls,
            source_capture_packet(pr_url, "base", "revision-head"),
        ));

    let outcome = handler
        .finalize_pr_transition(&execution_id, pr_url.to_owned(), WorkerPrCompletionTarget::Done, "test")
        .await;
    assert!(
        !matches!(outcome, StopOutcome::DbError),
        "finalize must succeed; got {outcome:?}"
    );
    let started = std::time::Instant::now();
    loop {
        let changed = harness
            .publisher
            .events
            .lock()
            .await
            .iter()
            .any(|(_, id, reason)| id == &root && reason == "review_guide_revision_update");
        if changed {
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "no review-guide change event was published"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    handler.review_guide_ready_from_probe(&root, pr_url, "revision-head");
    let updates: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM pr_review_guide_updates", [], |row| row.get(0))
        .unwrap();
    assert_eq!(updates, 1, "exactly one incremental update attempt");
}

pub fn latest_ledger(db: &WorkDb, work_item_id: &str, property: &str) -> (String, String) {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT basis, actor FROM task_status_audit
             WHERE work_item_id = ?1 AND property = ?2
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![work_item_id, property],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

pub fn assert_latest(db: &WorkDb, work_item_id: &str, property: &str, basis: &str, actor: &str) {
    assert_eq!(
        latest_ledger(db, work_item_id, property),
        (basis.to_owned(), actor.to_owned())
    );
}

pub fn set_pr_url(db: &WorkDb, work_item_id: &str, pr_url: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            rusqlite::params![work_item_id, pr_url],
        )
        .unwrap();
}

pub fn memory_db() -> (WorkDb, String) {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = create_test_product(&db);
    (db, product.id)
}

#[tokio::test]
async fn merged_design_pr_skips_design_doc_question_reconcile() {
    use crate::work::{CreateProjectInput, TaskKind};

    struct CountingAttentionsDetection {
        reconcile: AtomicUsize,
        backstop: AtomicUsize,
    }

    #[async_trait]
    impl boss_observation_contracts::AttentionsDetection for CountingAttentionsDetection {
        async fn reconcile_design_doc_questions(
            &self,
            _: &WorkDb,
            _: &str,
            _: &str,
            _: &str,
            _: bool,
        ) -> boss_observation_contracts::AttentionsCreated {
            self.reconcile.fetch_add(1, Ordering::SeqCst);
            None
        }

        async fn extract_doc_questions_backstop(
            &self,
            _: &WorkDb,
            _: &str,
            _: &str,
            _: &str,
            _: bool,
        ) -> boss_observation_contracts::AttentionsCreated {
            self.backstop.fetch_add(1, Ordering::SeqCst);
            None
        }

        async fn reconcile_task_followups(
            &self,
            _: &WorkDb,
            _: &str,
            _: &str,
            _: Option<&Path>,
        ) -> boss_observation_contracts::AttentionsCreated {
            None
        }
    }

    let workspace = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Design project")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let design = db
        .list_tasks(&product.id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .expect("project creates a design task");
    // Launch before the PR is bound: an explicit start is refused once the
    // item already has a PR.
    let execution = crate::test_support::request_manual_execution(&db, design.id.clone());
    assert_eq!(execution.kind, crate::work::ExecutionKind::ProjectDesign);
    let pr_url = "https://github.com/spinyfin/mono/pull/9102";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![design.id, pr_url],
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned worker pane"));

    let detection = Arc::new(CountingAttentionsDetection {
        reconcile: AtomicUsize::new(0),
        backstop: AtomicUsize::new(0),
    });
    let mut collaborators = CompletionCollaborators::noop();
    collaborators.attentions_detection = detection.clone();
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(pr_url)))
        .handler
        .with_collaborators(collaborators);

    let outcome = handler
        .finalize_pr_transition(&execution.id, pr_url.to_owned(), WorkerPrCompletionTarget::Done, "test")
        .await;
    assert!(
        !matches!(outcome, StopOutcome::DbError),
        "finalize must succeed; got {outcome:?}"
    );
    assert_eq!(
        detection.reconcile.load(Ordering::SeqCst),
        0,
        "merged design PRs must not open new design-doc question groups"
    );
    assert_eq!(detection.backstop.load(Ordering::SeqCst), 0);
}

#[cfg(test)]
fn assign_identified_finding(db: &WorkDb, root_id: &str, remediation_id: &str, pr_url: &str) {
    let reviewer = create_ready_chore_execution(db, root_id);
    let finding = serde_json::json!({
        "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
        "file": "src/lib.rs", "title": "Handle the error", "detail": "Return the error", "sources": ["codex-1"]
    });
    let payload = serde_json::json!({"batch_id":"unused", "verdict":{
        "batch_id":"unused", "pr_url": pr_url, "target_sha":"reviewed", "phase":"pre_merge",
        "summary":"One issue", "revision_warranted":true, "findings":[finding], "contradictions":[]
    }});
    let conn = db.connect().unwrap();
    for task in [root_id, remediation_id] {
        conn.execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            rusqlite::params![task, pr_url],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE work_executions SET pr_url = ?2 WHERE id = ?1",
        rusqlite::params![reviewer.id, pr_url],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
         VALUES ('verdict-proposal', ?1, ?2, 'review_verdict', ?3, 'verdict', 'applied', ?4)",
        rusqlite::params![reviewer.id, root_id, payload.to_string(), crate::work::now_string()],
    )
    .unwrap();
    crate::work::WorkDb::insert_review_verdict_in_tx(
        &conn,
        &reviewer.id,
        root_id,
        &crate::work::ReviewVerdictInput {
            head_sha: Some("reviewed".into()),
            findings_count: 1,
            revision_warranted: true,
            gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE pr_review_verdicts SET proposal_id = 'verdict-proposal', revision_task_id = ?1 WHERE execution_id = ?2",
        rusqlite::params![remediation_id, reviewer.id],
    )
    .unwrap();
}

#[tokio::test]
async fn stop_without_review_outcomes_is_incomplete_not_a_db_error() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    assign_identified_finding(&db, &chore_id, &chore_id, SOURCE_CAPTURE_PR_URL);
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None)).handler;

    let in_review = handler
        .finalize_pr_transition(
            &execution_id,
            SOURCE_CAPTURE_PR_URL.to_owned(),
            WorkerPrCompletionTarget::InReview,
            "test",
        )
        .await;
    assert!(
        !matches!(in_review, StopOutcome::DbError),
        "missing outcomes must not retry as a DB failure; got {in_review:?}"
    );
    assert!(
        matches!(in_review, StopOutcome::EscalationPending { .. }),
        "got {in_review:?}"
    );
    assert!(!db.get_execution(&execution_id).unwrap().status.is_terminal());
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items.iter().any(|item| {
            item.kind == boss_engine_storage_values::attention_kinds::REVIEW_OUTCOMES_NOT_SUBMITTED_ATTENTION_KIND
        }),
        "{items:?}"
    );

    let merged = handler
        .finalize_pr_transition(
            &execution_id,
            SOURCE_CAPTURE_PR_URL.to_owned(),
            WorkerPrCompletionTarget::Done,
            "test",
        )
        .await;
    assert!(
        !matches!(merged, StopOutcome::DbError),
        "merged completion without outcomes must not loop; got {merged:?}"
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_terminal());
}
