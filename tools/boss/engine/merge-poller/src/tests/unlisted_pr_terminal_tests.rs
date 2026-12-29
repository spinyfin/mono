//! Merge and close detection for pull requests whose row is on none of the
//! status-keyed candidate lists: a row held `active` for a review, and
//! revisions resting `in_review` under a root that is terminal or deleted.

use super::*;
use boss_observation_contracts::{CompletionRequests, ReviewBatchEnqueuer, StopOutcome};
use boss_protocol::{ExecutionKind, WorkExecution};
use boss_work_db::{CreateExecutionInput, ReviewBatchDispatch};

const PR: &str = "https://github.com/acme/widget/pull/3907";
const REPO: &str = "https://github.com/acme/widget.git";

/// A held review must never reach admission: fetching PR metadata for a
/// review that dispatch focus holds is the cost the sweep avoids.
struct RefusingEnqueuer;

#[async_trait]
impl ReviewBatchEnqueuer for RefusingEnqueuer {
    async fn enqueue(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: usize) -> anyhow::Result<ReviewBatchDispatch> {
        panic!("a review held by dispatch focus must not be enqueued")
    }
}

/// A completion handler, so the pass runs the deferred-admission subphase,
/// recording which executions it released.
struct AdmissionHandler {
    released: std::sync::Mutex<Vec<String>>,
    enqueuer: RefusingEnqueuer,
}

impl AdmissionHandler {
    fn new() -> Self {
        Self {
            released: std::sync::Mutex::new(Vec::new()),
            enqueuer: RefusingEnqueuer,
        }
    }
}

#[async_trait]
impl CompletionRequests for AdmissionHandler {
    fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
        Vec::new()
    }
    async fn recheck_background_nudge(&self, _execution_id: &str) -> Option<StopOutcome> {
        None
    }
    fn review_pool_size(&self) -> usize {
        16
    }
    async fn force_release(&self, execution_id: &str) {
        self.released.lock().unwrap().push(execution_id.to_owned());
    }
    async fn record_parent_pr_merge_cancellation(&self, _: &WorkExecution, _: ExecutionStatus, _: &str) {}
    async fn force_stop_execution(&self, _execution_id: &str) {}
    async fn recheck_for_pr(&self, _execution_id: &str) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    async fn recheck_for_pr_late(&self, _candidate: &crate::work::LatePrCandidate) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    fn reconcile_review_guide_source_from_probe(&self, _: &str, _: &str, _: &str, _: &str, _: i64) {}
    fn speculative_conflict_prediction_enabled(&self) -> bool {
        false
    }
    fn stacked_pr_auto_structuring_enabled(&self) -> bool {
        false
    }
    fn mechanical_rebase_enabled(&self) -> bool {
        false
    }
    fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
        &self.enqueuer
    }
}

/// A probe that counts how often each PR was asked about.
struct CountingProbe {
    inner: Arc<StubProbe>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl CountingProbe {
    fn new() -> Self {
        Self {
            inner: StubProbe::new(),
            asked: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn asked_about(&self, pr_url: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|url| *url == pr_url).count()
    }
}

#[async_trait]
impl MergeProbe for CountingProbe {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        self.asked.lock().unwrap().push(pr_url.to_owned());
        self.inner.probe(pr_url).await
    }
}

fn task(db: &WorkDb, id: &str) -> boss_protocol::Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a task, got {other:?}"),
    }
}

fn finished_implementation(db: &WorkDb, chore_id: &str) -> String {
    let execution = crate::work::test_support::request_manual_execution(db, chore_id);
    let (execution, run) = db
        .start_execution_run(&execution.id, "agent-1", "repo-1", "lease-1", "ws-1", "/ws/1")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    execution.id
}

/// A chore whose implementation finished and opened `pr`, held `active`
/// because the review of that PR could not be admitted. Returns
/// `(product_id, chore_id, implementation_execution_id)`.
fn chore_held_for_review(db: &WorkDb, name: &str, pr: &str) -> (String, String, String) {
    let product = create_test_product_with_repo(db, &format!("Product-{name}"), Some("git@github.com:acme/widget.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    let implementation = finished_implementation(db, &chore.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2, repo_remote_url = ?3 WHERE id = ?1",
            rusqlite::params![chore.id, pr, REPO],
        )
        .unwrap();
    db.file_admission_deferred_attention(&chore.id, pr).unwrap();
    (product.id, chore.id, implementation)
}

fn focus_on_another_project(db: &WorkDb) {
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.insert(
        boss_protocol::DispatchFocusTargetKind::Project,
        "proj_elsewhere".to_owned(),
    );
    db.save_dispatch_focus(&focus).unwrap();
}

/// A review guide queued for the PR, as one waits when focus holds it.
fn queued_review_guide(db: &WorkDb, chore_id: &str, pr: &str) -> (String, String) {
    let (series, comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(db, chore_id, pr, "base", "head");
    let attempt = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let attempt = db.dispatch_pr_review_guide_attempt(&attempt.id, chore_id).unwrap();
    (attempt.id, attempt.execution_id.expect("dispatch binds an execution"))
}

fn open_followups(db: &WorkDb, product_id: &str, chore_id: &str) -> usize {
    db.list_attention_groups(
        product_id,
        None,
        Some(chore_id),
        Some(boss_engine_storage_values::attention_kinds::FOLLOWUP_ATTENTION_KIND),
        None,
    )
    .unwrap()
    .len()
}

fn open_deferred_markers(db: &WorkDb) -> usize {
    db.list_open_attention_items_of_kind(crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
        .unwrap()
        .len()
}

async fn pass(db: &WorkDb, probe: &dyn MergeProbe, handler: &AdmissionHandler) -> SweepOutcome {
    run_one_pass(db, probe, &RecordingPublisher::default(), None, Some(handler), None).await
}

/// A chore finished and opened its PR; dispatch focus is on another project,
/// so its review was never admitted and the row stays `active` with a review
/// guide queued and a follow-up proposal open. The PR is then merged on
/// GitHub. The row must reach `done` on the merge alone.
#[tokio::test]
async fn merged_pr_finalizes_a_chore_held_for_a_review_that_focus_deferred() {
    let (_dir, db) = open_db();
    let (product_id, chore_id, implementation) = chore_held_for_review(&db, "held", PR);
    focus_on_another_project(&db);
    let (guide_attempt, guide_execution) = queued_review_guide(&db, &chore_id, PR);
    db.create_attention(boss_protocol::CreateAttentionInput {
        kind: boss_engine_storage_values::attention_kinds::FOLLOWUP_ATTENTION_KIND.to_owned(),
        association_task_id: Some(chore_id.clone()),
        source_kind: Some("task_transcript".to_owned()),
        source_task_id: Some(chore_id.clone()),
        proposed_name: Some("Tighten the adapter's command allowlist".to_owned()),
        proposed_description: Some("Noticed while granting commands.".to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(open_followups(&db, &product_id, &chore_id), 1);
    let handler = AdmissionHandler::new();
    let probe = CountingProbe::new();

    // While the PR is open the hold stands, and the row is watched.
    let held = pass(&db, &probe, &handler).await;
    assert_eq!(held.merged, 0);
    assert_eq!(held.review_admission_still_deferred, 1, "{held:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Active);
    assert_eq!(
        probe.asked_about(PR),
        1,
        "a row held for review must have its PR watched for a merge"
    );

    probe.inner.set(PR, PrLifecycleState::Merged);
    let merged = pass(&db, &probe, &handler).await;

    assert_eq!(merged.merged, 1, "{merged:?}");
    let chore = task(&db, &chore_id);
    assert_eq!(chore.status, TaskStatus::Done);
    assert!(chore.completed_at.is_some());
    assert_eq!(
        db.latest_status_audit_basis(&chore_id, "status").unwrap().as_deref(),
        Some("mark_chore_pr_merged"),
    );
    assert_eq!(db.get_merge_evidence(&chore_id).unwrap().unwrap().canonical_pr_url, PR);

    // The review that was still to come is cancelled, and says why.
    assert_eq!(
        db.get_execution(&guide_execution).unwrap().status,
        ExecutionStatus::Cancelled
    );
    let (guide_status, guide_reason): (String, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, error FROM pr_review_guide_attempts WHERE id = ?1",
            [&guide_attempt],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(guide_status, "cancelled");
    assert_eq!(guide_reason.as_deref(), Some("parent PR merged"));
    assert_eq!(handler.released.lock().unwrap().clone(), vec![guide_execution]);
    assert_eq!(
        open_deferred_markers(&db),
        0,
        "no review of a merged PR is still to be admitted"
    );

    // What the run produced is untouched, and its follow-up stays answerable.
    assert_eq!(
        db.get_execution(&implementation).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(open_followups(&db, &product_id, &chore_id), 1);

    // Nothing is left for a later pass to do.
    let after = pass(&db, &probe, &handler).await;
    assert_eq!(after.total_transitions(), 0, "{after:?}");
}

/// The hold with its review admitted but not finished: the reviewers are
/// queued when the PR merges. They are read-only, so they do not keep the row
/// off the watch, and the pass that records the merge retires them with the
/// reason recorded.
#[tokio::test]
async fn merged_pr_retires_the_review_still_queued_for_a_held_chore() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id, _) = chore_held_for_review(&db, "held-reviewing", PR);
    let input = crate::work::ReviewBatchCreateInput::builder()
        .cycle_root_id(chore_id.clone())
        .base_sha("base-sha")
        .classification(
            boss_protocol::ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                .profile(boss_protocol::ReviewProfile::Light)
                .subsystem_buckets(vec!["src".to_owned()])
                .build(),
        )
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(3907)
        .pr_url(PR)
        .target_sha("head-a")
        .build();
    let ReviewBatchDispatch::Created { batch, executions } = db.create_pre_merge_review_batch(input, REPO).unwrap()
    else {
        panic!("expected a new review batch");
    };
    assert!(!executions.is_empty());
    let probe = StubProbe::new();
    probe.set(PR, PrLifecycleState::Merged);

    let outcome = run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;

    assert_eq!(outcome.merged, 1, "{outcome:?}");
    // The merge poller retires the batch itself, with the merge as the reason,
    // so the inert-batch reaper has nothing left to reap.
    assert_eq!(outcome.review_batches_reaped, 0, "{outcome:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Done);
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .all(|item| item.kind != crate::work::PR_REVIEW_BATCH_STALE_ATTENTION_KIND),
        "a merge during a review is not a stale batch for a human to dismiss",
    );
    let conn = db.connect().unwrap();
    let batch_status: String = conn
        .query_row(
            "SELECT status FROM pr_review_batches WHERE id = ?1",
            [&batch.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(batch_status, "failed");
    for execution in &executions {
        let (status, reason): (String, Option<String>) = conn
            .query_row(
                "SELECT e.status,
                        (SELECT a.reason_code FROM task_status_audit a
                          WHERE a.execution_id = e.id AND a.property = 'execution_abandoned'
                          ORDER BY a.id DESC LIMIT 1)
                 FROM work_executions e WHERE e.id = ?1",
                [&execution.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "abandoned", "{}", execution.id);
        assert_eq!(reason.as_deref(), Some("review_batch_pr_ended"), "{}", execution.id);
    }
}

/// The same hold, with the PR closed instead: the row is retired as closed
/// without merging, exactly as an `in_review` row is.
#[tokio::test]
async fn closed_pr_retires_a_chore_held_for_review() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id, _) = chore_held_for_review(&db, "held-closed", PR);
    focus_on_another_project(&db);
    let handler = AdmissionHandler::new();
    let probe = CountingProbe::new();
    probe.inner.set(PR, PrLifecycleState::ClosedUnmerged);

    let outcome = pass(&db, &probe, &handler).await;

    assert_eq!(outcome.closed_unmerged, 1, "{outcome:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Done);
    assert_eq!(
        db.latest_status_audit_basis(&chore_id, "status").unwrap().as_deref(),
        Some("mark_chore_pr_closed_unmerged"),
    );
    assert_eq!(open_deferred_markers(&db), 0);
}

/// A held row is watched for merge or close only. Its PR going red or
/// conflicting while it waits for review changes nothing: that upkeep starts
/// when the review releases the row to `in_review`.
#[tokio::test]
async fn open_pr_of_a_held_chore_gets_no_upkeep() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id, _) = chore_held_for_review(&db, "held-red", PR);
    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(PR.to_owned(), Ok(probe_ci_failing(PR, "head-red")));

    let outcome = run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;

    assert_eq!(outcome.total_transitions(), 0, "{outcome:?}");
    let chore = task(&db, &chore_id);
    assert_eq!(chore.status, TaskStatus::Active);
    assert_eq!(chore.blocked_reason, None);
}

/// A row with a run in flight that could still push to the PR belongs to
/// that run. A row moved back to `active` to redo work whose PR was closed
/// must not be retired again under the run just started for it.
#[tokio::test]
async fn a_held_chore_with_a_writer_in_flight_is_left_to_that_run() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id, _) = chore_held_for_review(&db, "restarted", PR);
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .repo_remote_url(REPO)
            .build(),
    )
    .unwrap();
    let probe = CountingProbe::new();
    probe.inner.set(PR, PrLifecycleState::ClosedUnmerged);

    let outcome = run_one_pass(&db, &probe, &RecordingPublisher::default(), None, None, None).await;

    assert_eq!(outcome.closed_unmerged, 0, "{outcome:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Active);
    assert_eq!(probe.asked_about(PR), 0);
}

/// A probe that runs a one-shot hook while the GitHub probe is in flight,
/// after candidate listing has already completed and before the terminal
/// transition runs.
struct HookedProbe {
    inner: Arc<StubProbe>,
    asked: std::sync::atomic::AtomicUsize,
    on_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookedProbe {
    fn new(pr_url: &str, state: PrLifecycleState, on_probe: impl FnOnce() + Send + 'static) -> Self {
        let inner = StubProbe::new();
        inner.set(pr_url, state);
        Self {
            inner,
            asked: std::sync::atomic::AtomicUsize::new(0),
            on_probe: std::sync::Mutex::new(Some(Box::new(on_probe))),
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl MergeProbe for HookedProbe {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(hook) = self.on_probe.lock().unwrap().take() {
            hook();
        }
        self.inner.probe(pr_url).await
    }
}

/// If a writer execution is minted after the held row is listed and before the
/// GitHub probe returns (e.g. a board drop to Doing followed by execution
/// creation, or a redo started while the probe is in flight), neither the full
/// pass nor `reconcile_batch` may retire the row underneath that run.
#[tokio::test]
async fn writer_minted_while_probe_is_in_flight_keeps_held_chore_active() {
    for terminal_state in [PrLifecycleState::Merged, PrLifecycleState::ClosedUnmerged] {
        for use_reconcile_batch in [false, true] {
            let (_dir, db) = open_db();
            let (_product_id, chore_id, _) = chore_held_for_review(&db, "raced-redo", PR);
            let db_for_hook = db.clone();
            let chore_for_hook = chore_id.clone();
            let probe = HookedProbe::new(PR, terminal_state.clone(), move || {
                db_for_hook
                    .create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(chore_for_hook)
                            .kind(ExecutionKind::ChoreImplementation)
                            .status(ExecutionStatus::Ready)
                            .repo_remote_url(REPO)
                            .build(),
                    )
                    .unwrap();
            });
            let publisher = RecordingPublisher::default();

            let outcome = if use_reconcile_batch {
                let urls = [PR.to_owned()];
                reconcile_batch(&db, &probe, &publisher, None, None, None, &urls)
                    .await
                    .0
            } else {
                run_one_pass(&db, &probe, &publisher, None, None, None).await
            };

            assert_eq!(
                probe.asked(),
                1,
                "state={terminal_state:?} batch={use_reconcile_batch}: row must have been listed and probed"
            );
            assert_eq!(
                outcome.merged, 0,
                "state={terminal_state:?} batch={use_reconcile_batch}: {outcome:?}"
            );
            assert_eq!(
                outcome.closed_unmerged, 0,
                "state={terminal_state:?} batch={use_reconcile_batch}: {outcome:?}"
            );
            assert_eq!(
                task(&db, &chore_id).status,
                TaskStatus::Active,
                "state={terminal_state:?} batch={use_reconcile_batch}: row must remain active"
            );
            assert!(
                db.get_merge_evidence(&chore_id).unwrap().is_none(),
                "state={terminal_state:?} batch={use_reconcile_batch}: no merge evidence on refused transition"
            );
            assert_eq!(
                open_deferred_markers(&db),
                1,
                "state={terminal_state:?} batch={use_reconcile_batch}: deferred marker must remain untouched"
            );
        }
    }
}

/// The per-PR reconcile reaches the same row the full pass does.
#[tokio::test]
async fn targeted_reconcile_finalizes_a_held_chore_whose_pr_merged() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id, _) = chore_held_for_review(&db, "held-targeted", PR);
    let probe = StubProbe::new();

    // Open: probed, and no open-PR upkeep is run from the result.
    probe
        .states
        .lock()
        .unwrap()
        .insert(PR.to_owned(), Ok(probe_ci_failing(PR, "head-red")));
    let (open, _) = reconcile_one(
        &db,
        probe.as_ref(),
        &RecordingPublisher::default(),
        None,
        None,
        None,
        PR,
    )
    .await;
    assert_eq!(open.total_transitions(), 0, "{open:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Active);

    probe.set(PR, PrLifecycleState::Merged);
    let (merged, _) = reconcile_one(
        &db,
        probe.as_ref(),
        &RecordingPublisher::default(),
        None,
        None,
        None,
        PR,
    )
    .await;
    assert_eq!(merged.merged, 1, "{merged:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Done);
}

// ── revisions left in review under a root that cannot carry them ──────────

const CLOSED_PR: &str = "https://github.com/acme/widget/pull/3750";

/// How the row that owns the PR left the poller's lists.
#[derive(Clone, Copy, Debug)]
enum RootFate {
    Archived,
    DoneByHand,
    Deleted,
}

fn revision_in_review(db: &WorkDb, id: &str, root_id: &str, name: &str, created_via: &str) -> String {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at,
                                parent_task_id, created_via, autostart, last_status_actor)
             SELECT ?1, product_id, 'revision', ?3, '', 'in_review', '1', '1', ?2, ?4, 0, 'engine'
             FROM tasks WHERE id = ?2",
            rusqlite::params![id, root_id, name, created_via],
        )
        .unwrap();
    id.to_owned()
}

/// The owner of `CLOSED_PR` with four engine-minted revisions (three review
/// findings and a conflict resolution) resting in review, and the owner then
/// removed by `fate`.
fn orphaned_chain(db: &WorkDb, fate: RootFate) -> (String, String, Vec<String>) {
    let (product_id, root_id) = make_chore_in_review(db, &format!("owner-{fate:?}"), CLOSED_PR);
    let revisions = vec![
        revision_in_review(
            db,
            "task_rev_findings_1",
            &root_id,
            "PR #3750 review: 3 finding(s)",
            "pr_review:exec_a",
        ),
        revision_in_review(
            db,
            "task_rev_findings_2",
            &root_id,
            "PR #3750 review: 1 finding(s)",
            "pr_review:exec_b",
        ),
        revision_in_review(
            db,
            "task_rev_findings_3",
            &root_id,
            "PR #3750 review: 2 finding(s)",
            "pr_review:exec_c",
        ),
        revision_in_review(
            db,
            "task_rev_conflict",
            &root_id,
            "Resolve merge conflict against main",
            "merge-conflict:attempt_1",
        ),
    ];
    match fate {
        RootFate::Archived | RootFate::DoneByHand => {
            let status = if matches!(fate, RootFate::Archived) {
                "archived"
            } else {
                "done"
            };
            db.update_work_item(
                &root_id,
                WorkItemPatch {
                    status: Some(status.into()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
        }
        // A tombstone that did not take the revisions with it.
        RootFate::Deleted => {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET deleted_at = '5' WHERE id = ?1", [&root_id])
                .unwrap();
        }
    }
    (product_id, root_id, revisions)
}

fn revision_statuses(db: &WorkDb, revisions: &[String]) -> Vec<String> {
    let conn = db.connect().unwrap();
    revisions
        .iter()
        .map(|id| {
            conn.query_row("SELECT status FROM tasks WHERE id = ?1", [id], |row| row.get(0))
                .unwrap()
        })
        .collect()
}

/// Revisions are in review on a PR whose owning row is already archived, done
/// or deleted, so no list names that PR. The PR is then closed without
/// merging. Every revision must end, with the reason recorded, on the pass
/// that sees the close.
#[tokio::test]
async fn closed_pr_settles_in_review_revisions_whose_root_is_gone() {
    for fate in [RootFate::Archived, RootFate::DoneByHand, RootFate::Deleted] {
        let (_dir, db) = open_db();
        let (product_id, _root_id, revisions) = orphaned_chain(&db, fate);
        let probe = CountingProbe::new();
        let publisher = RecordingPublisher::default();

        // Still open: watched, and left in review.
        let open = run_one_pass(&db, &probe, &publisher, None, None, None).await;
        assert_eq!(open.total_transitions(), 0, "{fate:?}: {open:?}");
        assert_eq!(probe.asked_about(CLOSED_PR), 1, "{fate:?}: the PR must be watched");
        assert_eq!(revision_statuses(&db, &revisions), vec!["in_review"; 4], "{fate:?}");

        probe.inner.set(CLOSED_PR, PrLifecycleState::ClosedUnmerged);
        let closed = run_one_pass(&db, &probe, &publisher, None, None, None).await;

        assert_eq!(closed.orphaned_revisions_settled, 4, "{fate:?}: {closed:?}");
        assert_eq!(revision_statuses(&db, &revisions), vec!["done"; 4], "{fate:?}");
        for revision in &revisions {
            assert_eq!(
                db.latest_status_audit_basis(revision, "status").unwrap().as_deref(),
                Some(crate::work::ORPHANED_REVISION_PR_CLOSED_UNMERGED_BASIS),
                "{fate:?}: {revision} must record why it ended"
            );
            let completed_at: Option<String> = db
                .connect()
                .unwrap()
                .query_row("SELECT completed_at FROM tasks WHERE id = ?1", [revision], |row| {
                    row.get(0)
                })
                .unwrap();
            assert!(completed_at.is_some(), "{fate:?}: {revision}");
        }
        let events = publisher.events.lock().await.clone();
        for revision in &revisions {
            assert!(
                events.iter().any(|(product, item, reason)| product == &product_id
                    && item == revision
                    && reason == "pr_closed_unmerged"),
                "{fate:?}: the board must hear that {revision} ended, got {events:?}"
            );
        }

        // The chain is settled: the PR is no longer asked about.
        let asked = probe.asked_about(CLOSED_PR);
        let after = run_one_pass(&db, &probe, &publisher, None, None, None).await;
        assert_eq!(after.total_transitions(), 0, "{fate:?}: {after:?}");
        assert_eq!(probe.asked_about(CLOSED_PR), asked, "{fate:?}");
    }
}

/// A merge of the same PR ends the revisions too, recorded as a merge.
#[tokio::test]
async fn merged_pr_settles_in_review_revisions_whose_root_is_gone() {
    let (_dir, db) = open_db();
    let (_product_id, _root_id, revisions) = orphaned_chain(&db, RootFate::Archived);
    let probe = StubProbe::new();
    probe.set(CLOSED_PR, PrLifecycleState::Merged);

    let (outcome, _) = reconcile_one(
        &db,
        probe.as_ref(),
        &RecordingPublisher::default(),
        None,
        None,
        None,
        CLOSED_PR,
    )
    .await;

    assert_eq!(outcome.orphaned_revisions_settled, 4, "{outcome:?}");
    assert_eq!(revision_statuses(&db, &revisions), vec!["done"; 4]);
    assert_eq!(
        db.latest_status_audit_basis(&revisions[0], "status")
            .unwrap()
            .as_deref(),
        Some(crate::work::ORPHANED_REVISION_PR_MERGED_BASIS),
    );
}

/// A pass with no completion handler (so no batch admission): a held row whose
/// `pr_review` is still queued, because focus is on another project, goes to
/// `done` when the PR ends. The queued review is cancelled with the reason
/// rather than left to spawn against a PR that is gone.
async fn single_reviewer_held_row_ends_with(state: PrLifecycleState, reason: &str) {
    let (_dir, db) = open_db();
    let (_product_id, chore_id, _) = chore_held_for_review(&db, "held-single", PR);
    focus_on_another_project(&db);
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(REPO)
                .build(),
        )
        .unwrap();
    let probe = StubProbe::new();
    probe.set(PR, state);

    let outcome = run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;

    assert_eq!(outcome.merged + outcome.closed_unmerged, 1, "{outcome:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Done);
    let execution = db.get_execution(&review.id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Cancelled);
    assert_eq!(execution.last_error.as_deref(), Some(reason));
}

#[tokio::test]
async fn merged_pr_cancels_the_single_reviewer_still_queued_for_a_held_chore() {
    single_reviewer_held_row_ends_with(PrLifecycleState::Merged, "parent PR merged").await;
}

#[tokio::test]
async fn closed_pr_cancels_the_single_reviewer_still_queued_for_a_held_chore() {
    single_reviewer_held_row_ends_with(PrLifecycleState::ClosedUnmerged, "PR closed unmerged").await;
}

fn recovery_publisher() -> boss_execution_contracts::test_doubles::RecordingPublisherWithFlag {
    RecordingPublisher::with_enabled_flag(boss_feature_flags::ENDED_PR_REVIEW_RECOVERY_FLAG)
}

/// Seed a card already stuck in `blocked: workspace_positioning_refused` with
/// an open `workspace_positioning_refused` attention item (the state left
/// behind when a late `pr_review` hit `PositioningRefused` on a merged or
/// closed PR).
fn seed_already_stuck_positioning_refused_chore(db: &WorkDb, name: &str, pr: &str) -> (String, String) {
    let (product_id, chore_id, _) = chore_held_for_review(db, name, pr);
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Claimed)
                .pr_url(pr)
                .repo_remote_url(REPO)
                .build(),
        )
        .unwrap();
    db.record_workspace_positioning_refusal(
        &review.id,
        "review-worker-25",
        None,
        "Cube command failed: refused",
        "PR 3907 (acme/widget) is MERGED — cannot position on a non-open PR.",
    )
    .unwrap();
    let stuck = task(db, &chore_id);
    assert_eq!(stuck.status, TaskStatus::Blocked);
    assert_eq!(
        stuck.blocked_reason.as_deref(),
        Some(crate::work::WORKSPACE_POSITIONING_REFUSED)
    );
    assert!(stuck.blocked_detail.is_some());
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .any(|item| item.status == "open" && item.kind == crate::work::WORKSPACE_POSITIONING_REFUSED)
    );
    (product_id, chore_id)
}

#[tokio::test]
async fn already_stuck_positioning_refused_card_recovers_to_done_and_closes_attention_on_merge() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id) = seed_already_stuck_positioning_refused_chore(&db, "stuck-5737", PR);
    let input = crate::work::ReviewBatchCreateInput::builder()
        .cycle_root_id(chore_id.clone())
        .base_sha("base-sha")
        .classification(
            boss_protocol::ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                .profile(boss_protocol::ReviewProfile::Deep)
                .subsystem_buckets(vec!["src".to_owned()])
                .build(),
        )
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(3907)
        .pr_url(PR)
        .target_sha("head-a")
        .build();
    let _ = db.create_pre_merge_review_batch(input, REPO).unwrap();

    // While the PR is genuinely open, the merge poller leaves the real block
    // and its attention item untouched.
    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(PR.to_owned(), Ok(probe_ci_failing(PR, "head-a")));
    let open = run_one_pass(&db, probe.as_ref(), &recovery_publisher(), None, None, None).await;
    assert_eq!(open.total_transitions(), 0, "{open:?}");
    let still_blocked = task(&db, &chore_id);
    assert_eq!(still_blocked.status, TaskStatus::Blocked);
    assert_eq!(
        still_blocked.blocked_reason.as_deref(),
        Some(crate::work::WORKSPACE_POSITIONING_REFUSED)
    );
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .any(|item| item.status == "open" && item.kind == crate::work::WORKSPACE_POSITIONING_REFUSED)
    );

    // Once the PR is merged, the next pass moves the stuck card to Done,
    // clears blocked_reason and blocked_detail, closes the positioning
    // attention item, and triggers the eligible PostMerge review batch.
    probe.set_probe(
        PR,
        PrLifecycleProbe::builder()
            .url(PR.to_owned())
            .state(PrLifecycleState::Merged)
            .maybe_base_ref_oid(Some("base-sha".to_owned()))
            .maybe_head_ref_oid(Some("head-a".to_owned()))
            .maybe_merge_commit_oid(Some("merge-sha-3907".to_owned()))
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build(),
    );
    let merged = run_one_pass(&db, probe.as_ref(), &recovery_publisher(), None, None, None).await;
    assert_eq!(merged.merged, 1, "{merged:?}");

    let recovered = task(&db, &chore_id);
    assert_eq!(recovered.status, TaskStatus::Done);
    assert!(recovered.blocked_reason.is_none());
    assert!(recovered.blocked_detail.is_none());
    assert!(recovered.completed_at.is_some());
    assert_eq!(db.get_merge_evidence(&chore_id).unwrap().unwrap().canonical_pr_url, PR);
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .all(|item| item.status != "open"),
        "all open positioning/deferred attentions must close on recovery"
    );
    assert!(db.list_positioning_holds().unwrap().is_empty());
    assert!(
        db.review_batch_for_target(&chore_id, boss_protocol::ReviewBatchPhase::PostMerge, "merge-sha-3907")
            .unwrap()
            .is_some(),
        "post-merge review path must still create the PostMerge batch for a Deep PR"
    );
}

#[tokio::test]
async fn already_stuck_positioning_refused_card_retires_via_closed_unmerged_when_pr_closed() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id) = seed_already_stuck_positioning_refused_chore(&db, "stuck-closed", PR);
    let probe = StubProbe::new();
    probe.set(PR, PrLifecycleState::ClosedUnmerged);

    let (outcome, _) = reconcile_one(&db, probe.as_ref(), &recovery_publisher(), None, None, None, PR).await;

    assert_eq!(outcome.closed_unmerged, 1, "{outcome:?}");
    assert_eq!(outcome.merged, 0, "{outcome:?}");
    let retired = task(&db, &chore_id);
    assert_eq!(retired.status, TaskStatus::Done);
    assert!(retired.blocked_reason.is_none());
    assert!(retired.blocked_detail.is_none());
    assert!(db.get_merge_evidence(&chore_id).unwrap().is_none());
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .all(|item| item.status != "open")
    );
}

#[tokio::test]
async fn unlisted_blocked_card_finishes_on_merge_and_keeps_existing_handling_on_unmerged_close() {
    let (_dir, db) = open_db();
    let (_product_id, chore_id) = make_chore_in_review(&db, "blocked-signoff", PR);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET status = 'blocked',
                 blocked_reason = 'deletion_signoff',
                 blocked_detail = 'Removed public helper'
             WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.upsert_work_item_attention(
        &chore_id,
        boss_engine_storage_values::attention_kinds::MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND,
        "Deletion sign-off required",
        "Removed public helper",
    )
    .unwrap();

    // Closed without merging keeps existing handling: unlisted human-gated
    // blocks are not silently retired as closed-unmerged.
    let closed_probe = StubProbe::new();
    closed_probe.set(PR, PrLifecycleState::ClosedUnmerged);
    let closed = run_one_pass(&db, closed_probe.as_ref(), &recovery_publisher(), None, None, None).await;
    assert_eq!(closed.closed_unmerged, 0, "{closed:?}");
    assert_eq!(task(&db, &chore_id).status, TaskStatus::Blocked);
    assert_eq!(task(&db, &chore_id).blocked_reason.as_deref(), Some("deletion_signoff"));

    // Merging into the default branch finishes the work item, while keeping the
    // HumanDecision deletion sign-off attention open until a human acknowledges it.
    let merged_probe = StubProbe::new();
    merged_probe.set(PR, PrLifecycleState::Merged);
    let merged = run_one_pass(&db, merged_probe.as_ref(), &recovery_publisher(), None, None, None).await;
    assert_eq!(merged.merged, 1, "{merged:?}");
    let finished = task(&db, &chore_id);
    assert_eq!(finished.status, TaskStatus::Done);
    assert!(finished.blocked_reason.is_none());
    assert!(finished.blocked_detail.is_none());
    let open_signoff: Vec<_> = db
        .list_attention_items_for_work_item(&chore_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.status == "open")
        .collect();
    assert_eq!(open_signoff.len(), 1, "{open_signoff:?}");
    assert_eq!(
        open_signoff[0].kind,
        boss_engine_storage_values::attention_kinds::MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND
    );
}

#[tokio::test]
async fn orphaned_delivered_revision_stuck_on_positioning_refusal_settles_to_done() {
    let (_dir, db) = open_db();
    let (_product_id, root_id) = make_chore_in_review(&db, "done-root", CLOSED_PR);
    let rev_id = revision_in_review(
        &db,
        "task_rev_delivered_stuck",
        &root_id,
        "PR #3750 review: 1 finding(s)",
        "pr_review:exec_stuck",
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![rev_id, CLOSED_PR],
        )
        .unwrap();
    let impl_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(REPO)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = '10' WHERE id = ?1",
            [&impl_exec.id],
        )
        .unwrap();
    let review_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Claimed)
                .pr_url(CLOSED_PR)
                .repo_remote_url(REPO)
                .build(),
        )
        .unwrap();
    db.record_workspace_positioning_refusal(
        &review_exec.id,
        "review-worker-1",
        None,
        "Cube command failed: refused",
        "PR 3750 is MERGED",
    )
    .unwrap();
    db.update_work_item(
        &root_id,
        WorkItemPatch {
            status: Some("done".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    assert_eq!(task(&db, &rev_id).status, TaskStatus::Blocked);

    let probe = StubProbe::new();
    probe.set(CLOSED_PR, PrLifecycleState::Merged);
    let outcome = run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;
    assert_eq!(outcome.orphaned_revisions_settled, 1, "{outcome:?}");

    let settled = task(&db, &rev_id);
    assert_eq!(settled.status, TaskStatus::Done);
    assert!(settled.blocked_reason.is_none());
    assert!(settled.blocked_detail.is_none());
    assert!(
        db.list_attention_items_for_work_item(&rev_id)
            .unwrap()
            .iter()
            .all(|item| item.status != "open")
    );
}

#[tokio::test]
async fn kill_switch_off_skips_extra_blocked_card_merge_probes() {
    let (_dir, db) = open_db();
    let (_product_id, stuck_id) = seed_already_stuck_positioning_refused_chore(&db, "stuck-flag-off", PR);
    let (_product_id2, gated_id) = make_chore_in_review(&db, "blocked-signoff-flag-off", PR);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET status = 'blocked',
                 blocked_reason = 'deletion_signoff',
                 blocked_detail = 'Removed public helper',
                 pr_url = ?2
             WHERE id = ?1",
            rusqlite::params![gated_id, format!("{PR}-gated")],
        )
        .unwrap();

    let probe = StubProbe::new();
    probe.set(PR, PrLifecycleState::Merged);
    probe.set(&format!("{PR}-gated"), PrLifecycleState::Merged);
    let outcome = run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;
    assert_eq!(outcome.total_transitions(), 0, "{outcome:?}");
    assert_eq!(task(&db, &stuck_id).status, TaskStatus::Blocked);
    assert_eq!(task(&db, &gated_id).status, TaskStatus::Blocked);
}
