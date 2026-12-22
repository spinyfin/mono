//! A revision held for review on a PR whose owning row is outside dispatch
//! focus, followed from admission to the verdict that settles its push.
//!
//! Every batch here is a real admission whose two reviewers report and whose
//! supervisor's verdict is applied.

use boss_engine_runtime::work::WorkDbTestCreators;
use boss_protocol::{DispatchFocus, DispatchFocusTargetKind, RequestExecutionInput};
use boss_work_db_fixtures::WorkDbFixtures;

use super::*;
use crate::work::{PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND, ReviewBatchDispatch};
use boss_engine_storage_values::attention_kinds::PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND;

const REPO: &str = "https://github.com/example/repo";
const HEAD: &str = "head-sha";

/// An `in_review` PR-owning row that is outside the focus set.
fn out_of_focus_root(db: &WorkDb) -> String {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "PR owner");
    bind_open_pr(db, &root.id);
    db.save_dispatch_focus(&focus_elsewhere()).unwrap();
    assert!(!db.work_item_in_dispatch_focus(&root.id, &focus_elsewhere()).unwrap());
    root.id
}

fn focus_elsewhere() -> DispatchFocus {
    let mut focus = DispatchFocus::default();
    focus.insert(DispatchFocusTargetKind::Project, "proj_elsewhere".to_owned());
    focus
}

/// A revision of `root_id`, finished and held `active` with the root's PR on
/// it. `launched` says whether it was started with `bossctl agents launch`.
fn hold_revision(db: &WorkDb, root_id: &str, launched: bool) -> String {
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(HEAD);
    let revision = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root_id)
                .description("test revision ask")
                .build(),
            &checker,
        )
        .unwrap();
    let implementation = if launched {
        db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&revision.id)
                .force(true)
                .build(),
        )
        .unwrap()
    } else {
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap()
    };
    // Every run of the revision is over: the one that pushed, and any the
    // engine queued for it on creation.
    raw(db)
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            params![implementation.id],
        )
        .unwrap();
    raw(db)
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1 AND id != ?2",
            params![revision.id, implementation.id],
        )
        .unwrap();
    raw(db)
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
            params![revision.id, PR_URL],
        )
        .unwrap();
    assert_eq!(
        db.work_item_in_dispatch_focus(&revision.id, &focus_elsewhere())
            .unwrap(),
        launched
    );
    revision.id
}

fn held_revision_on_out_of_focus_root(db: &WorkDb, launched: bool) -> (String, String) {
    let root_id = out_of_focus_root(db);
    let revision_id = hold_revision(db, &root_id, launched);
    (root_id, revision_id)
}

/// Admission for the revision's push, as its completion requests it.
fn admit_for_revision(db: &WorkDb, root_id: &str, revision_id: &str) -> ReviewBatchDispatch {
    let mut input = batch_input(root_id.to_owned(), HEAD);
    input.legacy_task_id = Some(revision_id.to_owned());
    db.create_pre_merge_review_batch(input, REPO).unwrap()
}

fn open_deferred_markers(db: &WorkDb) -> Vec<String> {
    db.list_open_attention_items_of_kind(PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
        .unwrap()
        .into_iter()
        .filter_map(|item| item.work_item_id)
        .collect()
}

/// Both reviewers report, the supervisor returns a clean verdict, and the
/// verdict is applied against a PR still at `HEAD`.
fn review_to_a_clean_verdict(
    db: &WorkDb,
    root_id: &str,
    batch: &boss_protocol::ReviewBatch,
    reviewers: &[crate::work::WorkExecution],
) {
    let batch_id = &batch.id;
    for reviewer in reviewers {
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &reviewer.id,
            work_item_id: root_id,
            kind: ProposalKind::ReviewReport,
            payload_json: &format!(
                r#"{{"batch_id":"{batch_id}","target_sha":"{HEAD}","report":{{"batch_id":"{batch_id}","pr_url":"{PR_URL}","target_sha":"{HEAD}","phase":"pre_merge","summary":"Clean.","coverage":{{"files_inspected":[],"files_omitted":[],"limitations":[]}},"findings":[]}}}}"#
            ),
            idempotency_key: "report",
        })
        .unwrap()
        .unwrap();
    }
    let supervisor = db
        .review_batch_members(batch_id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|member| member.execution_id)
        .expect("both reports dispatch the supervisor");
    let verdict = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &supervisor,
            work_item_id: root_id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &clean_verdict_payload(batch_id, HEAD),
            idempotency_key: "verdict",
        })
        .unwrap()
        .unwrap();
    apply_verdict(
        db,
        &verdict.proposal.id,
        &FakePrStateChecker::always(PrOpenState::Open).with_head_sha(HEAD),
    )
    .unwrap();
    assert_eq!(
        db.review_batch(batch_id).unwrap().unwrap().status,
        ReviewBatchStatus::Completed
    );
}

/// The launch on the revision carries to the review of what it pushed: the
/// batch is admitted for the revision, and its verdict moves the revision out
/// of `active`.
#[test]
fn a_launched_revisions_review_is_admitted_through_focus_and_releases_it() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = held_revision_on_out_of_focus_root(&db, true);

    let ReviewBatchDispatch::Created { batch, executions } = admit_for_revision(&db, &root_id, &revision_id) else {
        panic!("the launched revision's review must be admitted through focus");
    };
    assert_eq!(batch.producing_work_item_id.as_deref(), Some(revision_id.as_str()));
    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::Active);

    review_to_a_clean_verdict(&db, &root_id, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::InReview);
    assert!(open_deferred_markers(&db).is_empty());
}

/// Focus defers the review of a revision that was not launched, and the
/// deferral is marked on the revision. `bossctl review start` then runs the
/// review, admitted against the root. The marker clears when that batch is
/// admitted, and its verdict releases the revision it never named.
#[test]
fn a_review_started_for_the_root_releases_the_revision_that_was_deferred() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = held_revision_on_out_of_focus_root(&db, false);
    assert!(matches!(
        admit_for_revision(&db, &root_id, &revision_id),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    db.file_admission_deferred_attention(&revision_id, PR_URL).unwrap();
    assert_eq!(open_deferred_markers(&db), vec![revision_id.clone()]);

    let ReviewBatchDispatch::Created { batch, executions } = db
        .request_pre_merge_review_batch_for_pool(batch_input(root_id.clone(), HEAD), 16)
        .unwrap()
    else {
        panic!("an explicit review start must be admitted");
    };
    assert_eq!(
        batch.producing_work_item_id, None,
        "an explicit start is admitted against the row that owns the PR"
    );
    assert!(
        open_deferred_markers(&db).is_empty(),
        "the review is running, so nothing is deferred any more"
    );

    review_to_a_clean_verdict(&db, &root_id, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::InReview);
    assert!(open_deferred_markers(&db).is_empty());
}

/// Two revisions of one PR are both deferred. The verdict of the one review
/// that covers both releases both.
#[test]
fn a_verdict_releases_every_revision_held_for_its_head() {
    let (_dir, db) = open_db();
    let root_id = out_of_focus_root(&db);
    let revisions = [hold_revision(&db, &root_id, false), hold_revision(&db, &root_id, false)];
    for revision_id in &revisions {
        assert!(matches!(
            admit_for_revision(&db, &root_id, revision_id),
            ReviewBatchDispatch::AdmissionDeferred
        ));
    }

    let ReviewBatchDispatch::Created { batch, executions } = db
        .request_pre_merge_review_batch_for_pool(batch_input(root_id.clone(), HEAD), 16)
        .unwrap()
    else {
        panic!("an explicit review start must be admitted");
    };
    review_to_a_clean_verdict(&db, &root_id, &batch, &executions);

    for revision_id in &revisions {
        assert_eq!(read_task(&db, revision_id).status, TaskStatus::InReview);
    }
}

/// A batch admitted for one head resolves the deferred marker of the revisions
/// awaiting that head only. A revision whose review is deferred at a different
/// head keeps its marker, because its own push is still waiting to be admitted.
#[test]
fn a_batch_leaves_the_marker_of_a_revision_awaiting_another_head() {
    let (_dir, db) = open_db();
    let root_id = out_of_focus_root(&db);
    let matching = hold_revision(&db, &root_id, false);
    let other = hold_revision(&db, &root_id, false);

    assert!(matches!(
        admit_for_revision(&db, &root_id, &matching),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    let mut later = batch_input(root_id.clone(), "later-head-sha");
    later.legacy_task_id = Some(other.clone());
    assert!(matches!(
        db.create_pre_merge_review_batch(later, REPO).unwrap(),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    db.file_admission_deferred_attention(&matching, PR_URL).unwrap();
    db.file_admission_deferred_attention(&other, PR_URL).unwrap();

    let ReviewBatchDispatch::Created { .. } = db
        .request_pre_merge_review_batch_for_pool(batch_input(root_id.clone(), HEAD), 16)
        .unwrap()
    else {
        panic!("an explicit review start must be admitted");
    };

    assert_eq!(
        open_deferred_markers(&db),
        vec![other],
        "only the revision awaiting a different head stays marked"
    );
}

// ── a revision whose review was deferred for a full review pool ────────────

/// A review pool with room for one batch at a time.
const ONE_BATCH_POOL: usize = crate::work::PRE_MERGE_BATCH_RESERVATION_UNITS as usize;

/// Another PR's review takes the pool's only slot, so every other admission
/// defers. Returns the occupying batch.
fn fill_the_pool(db: &WorkDb) -> String {
    let product = create_test_product(db);
    let other = create_test_chore_manual(db, product.id, "Other PR owner");
    bind_open_pr(db, &other.id);
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch_for_pool(batch_input(other.id, "other-head"), REPO, ONE_BATCH_POOL)
        .unwrap()
    else {
        panic!("an empty pool must admit the occupying review");
    };
    batch.id
}

/// The occupying review settles, freeing the pool's slot.
fn free_the_pool(db: &WorkDb, occupying_batch_id: &str) {
    raw(db)
        .execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            params![occupying_batch_id],
        )
        .unwrap();
}

/// An `in_review` PR-owning row inside dispatch focus, with a revision held
/// on it after its run ended by declaring delivery.
fn delivered_revision_on_in_focus_root(db: &WorkDb) -> (String, String) {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "PR owner");
    bind_open_pr(db, &root.id);
    let revision_id = hold_revision(db, &root.id, false);
    raw(db)
        .execute(
            "UPDATE work_executions
             SET run_done_declared_at = '1', run_done_outcome = 'delivered'
             WHERE work_item_id = ?1 AND kind = 'revision_implementation'",
            params![revision_id],
        )
        .unwrap();
    (root.id, revision_id)
}

fn revision_input(root_id: &str, revision_id: &str) -> ReviewBatchCreateInput {
    let mut input = batch_input(root_id.to_owned(), HEAD);
    input.legacy_task_id = Some(revision_id.to_owned());
    input
}

fn contributed_head(db: &WorkDb, revision_id: &str) -> Option<String> {
    raw(db)
        .query_row(
            "SELECT revision_stop_contributed_head FROM work_executions
             WHERE work_item_id = ?1 AND kind = 'revision_implementation' AND status = 'completed'",
            params![revision_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn open_unplaceable_items(db: &WorkDb) -> Vec<String> {
    db.list_open_attention_items_of_kind(PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND)
        .unwrap()
        .into_iter()
        .filter_map(|item| item.work_item_id)
        .collect()
}

/// Both leaf reviewers of `batch` die with no retry left, so the batch fails.
fn fail_the_batch(db: &WorkDb, batch: &boss_protocol::ReviewBatch, reviewers: &[crate::work::WorkExecution]) {
    for reviewer in reviewers {
        raw(db)
            .execute(
                "UPDATE pr_review_batch_members SET attempt = 2 WHERE execution_id = ?1",
                params![reviewer.id],
            )
            .unwrap();
        assert!(db.fail_review_batch_member_for_execution(&reviewer.id).unwrap());
    }
    db.try_advance_review_batch_quorum(&batch.id).unwrap();
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
}

/// The revision's review is deferred because the pool is full. The deferral
/// records the head the revision pushed. When the retry later creates the
/// batch, that batch's verdict finds the revision and releases it.
#[test]
fn a_verdict_releases_a_revision_whose_review_was_deferred_for_a_full_pool() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = delivered_revision_on_in_focus_root(&db);
    assert_eq!(
        contributed_head(&db, &revision_id),
        None,
        "fixture starts with no recorded contributed head"
    );

    let occupier = fill_the_pool(&db);
    assert!(matches!(
        db.create_pre_merge_review_batch_for_pool(revision_input(&root_id, &revision_id), REPO, ONE_BATCH_POOL)
            .unwrap(),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    free_the_pool(&db, &occupier);
    assert_eq!(
        contributed_head(&db, &revision_id).as_deref(),
        Some(HEAD),
        "a deferral still records the head the revision is held for"
    );

    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch_for_pool(revision_input(&root_id, &revision_id), REPO, ONE_BATCH_POOL)
        .unwrap()
    else {
        panic!("the retry must be admitted once the pool has room");
    };
    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::Active);

    review_to_a_clean_verdict(&db, &root_id, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::InReview);
    assert!(open_unplaceable_items(&db).is_empty());
}

/// Same deferral, but the batch the retry creates fails instead of reaching a
/// verdict. A failed batch is a decision too, and releases the revision.
#[test]
fn a_failed_batch_releases_a_revision_whose_review_was_deferred_for_a_full_pool() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = delivered_revision_on_in_focus_root(&db);
    let occupier = fill_the_pool(&db);
    assert!(matches!(
        db.create_pre_merge_review_batch_for_pool(revision_input(&root_id, &revision_id), REPO, ONE_BATCH_POOL)
            .unwrap(),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    free_the_pool(&db, &occupier);
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch_for_pool(revision_input(&root_id, &revision_id), REPO, ONE_BATCH_POOL)
        .unwrap()
    else {
        panic!("the retry must be admitted once the pool has room");
    };

    fail_the_batch(&db, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::InReview);
    assert!(open_unplaceable_items(&db).is_empty());
}

/// A review created for a revision by a path that never recorded its head can
/// never find it. The revision is not moved, and the decision says so.
#[test]
fn a_verdict_that_cannot_find_its_held_revision_raises_an_attention_item() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = delivered_revision_on_in_focus_root(&db);

    // Admitted against the root alone, so nothing records a head on the revision.
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(batch_input(root_id.clone(), HEAD), REPO)
        .unwrap()
    else {
        panic!("the root's review must be admitted");
    };
    assert_eq!(contributed_head(&db, &revision_id), None);

    review_to_a_clean_verdict(&db, &root_id, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::Active);
    assert_eq!(open_unplaceable_items(&db), vec![revision_id.clone()]);

    // Once admission records the head the revision awaits, a review can find
    // it again, so the item comes down.
    assert!(matches!(
        db.create_pre_merge_review_batch(revision_input(&root_id, &revision_id), REPO)
            .unwrap(),
        ReviewBatchDispatch::ExistingBatch { .. }
    ));
    assert_eq!(contributed_head(&db, &revision_id).as_deref(), Some(HEAD));
    assert!(open_unplaceable_items(&db).is_empty());
}

/// A failed batch that cannot find the revision it should release raises the
/// same item rather than returning silently.
#[test]
fn a_failed_batch_that_cannot_find_its_held_revision_raises_an_attention_item() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = delivered_revision_on_in_focus_root(&db);
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(batch_input(root_id.clone(), HEAD), REPO)
        .unwrap()
    else {
        panic!("the root's review must be admitted");
    };

    fail_the_batch(&db, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::Active);
    assert_eq!(open_unplaceable_items(&db), vec![revision_id]);
}

/// Helper: raise an open `pr_review_held_revision_unplaceable` item on a held
/// revision by settling a root-only review batch while the revision has no
/// recorded contributed head.
fn flag_unplaceable_revision(db: &WorkDb) -> (String, String) {
    let (root_id, revision_id) = delivered_revision_on_in_focus_root(db);
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(batch_input(root_id.clone(), HEAD), REPO)
        .unwrap()
    else {
        panic!("the root's review must be admitted");
    };
    review_to_a_clean_verdict(db, &root_id, &batch, &executions);
    assert_eq!(read_task(db, &revision_id).status, TaskStatus::Active);
    assert_eq!(open_unplaceable_items(db), vec![revision_id.clone()]);
    (root_id, revision_id)
}

/// Releasing a flagged revision through `release_review_hold` (both
/// unconditional and verdict-gated) clears its unplaceable attention item.
#[test]
fn release_review_hold_resolves_unplaceable_attention() {
    let (_dir, db) = open_db();
    let (_root_id, revision_id) = flag_unplaceable_revision(&db);

    assert!(db.release_review_hold(&revision_id, None).unwrap());
    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::InReview);
    assert!(open_unplaceable_items(&db).is_empty());

    // Verdict-gated release (deferred-admission fallback / run_done path).
    let (_dir2, db2) = open_db();
    let (root_id2, revision_id2) = flag_unplaceable_revision(&db2);
    assert!(db2.release_review_hold(&revision_id2, Some(&root_id2)).unwrap());
    assert_eq!(read_task(&db2, &revision_id2).status, TaskStatus::InReview);
    assert!(open_unplaceable_items(&db2).is_empty());
}

/// Moving a flagged revision off `active` (manual move, archive, delete) or
/// merging its PR clears the open unplaceable attention item.
#[test]
fn manual_move_archive_delete_and_pr_merge_resolve_unplaceable_attention() {
    // Manual status move (the action the attention body instructs).
    let (_dir, db) = open_db();
    let (_root_id, revision_id) = flag_unplaceable_revision(&db);
    db.update_task(
        &revision_id,
        boss_protocol::WorkItemPatch::builder().status("in_review").build(),
        "human",
    )
    .unwrap();
    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::InReview);
    assert!(open_unplaceable_items(&db).is_empty());

    // Archive.
    let (_dir, db) = open_db();
    let (_root_id, revision_id) = flag_unplaceable_revision(&db);
    db.update_task(
        &revision_id,
        boss_protocol::WorkItemPatch::builder().status("archived").build(),
        "human",
    )
    .unwrap();
    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::Archived);
    assert!(open_unplaceable_items(&db).is_empty());

    // Soft-delete.
    let (_dir, db) = open_db();
    let (_root_id, revision_id) = flag_unplaceable_revision(&db);
    db.delete_work_item(&revision_id).unwrap();
    assert!(open_unplaceable_items(&db).is_empty());

    // PR merge settles the chain and clears the item.
    let (_dir, db) = open_db();
    let (root_id, _revision_id) = flag_unplaceable_revision(&db);
    db.mark_chore_pr_merged(&root_id, PR_URL).unwrap();
    assert!(open_unplaceable_items(&db).is_empty());
}

/// `settle_revision_review_hold` records the awaited head even when no batch
/// exists yet (`NoBatch`) or the batch is still running (`AwaitingBatch`), and
/// clears any open unplaceable attention item as soon as the head is recorded.
#[test]
fn settle_revision_review_hold_resolves_unplaceable_attention_when_recording_head() {
    let (_dir, db) = open_db();
    let (_root_id, revision_id) = flag_unplaceable_revision(&db);

    let settlement = db
        .settle_revision_review_hold(&revision_id, "newer-head-without-batch")
        .unwrap();
    assert_eq!(settlement, crate::work::ReviewHoldSettlement::NoBatch);
    assert_eq!(
        contributed_head(&db, &revision_id).as_deref(),
        Some("newer-head-without-batch")
    );
    assert!(open_unplaceable_items(&db).is_empty());
}

/// A revision with an unfinished non-reviewer execution is still being worked
/// on and must not be flagged as unplaceable when a review decision settles.
#[test]
fn revision_with_unfinished_non_reviewer_run_is_not_flagged_unplaceable() {
    let (_dir, db) = open_db();
    let (root_id, revision_id) = delivered_revision_on_in_focus_root(&db);

    // Attach an unfinished non-`pr_review` execution (e.g. a CI-remediation run).
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(revision_id.clone())
            .kind(ExecutionKind::CiRemediation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(batch_input(root_id.clone(), HEAD), REPO)
        .unwrap()
    else {
        panic!("the root's review must be admitted");
    };
    review_to_a_clean_verdict(&db, &root_id, &batch, &executions);

    assert_eq!(read_task(&db, &revision_id).status, TaskStatus::Active);
    assert!(
        open_unplaceable_items(&db).is_empty(),
        "a revision with an unfinished non-reviewer run is not held unplaceable"
    );
}
