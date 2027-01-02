//! Each link between an approved commit and the PR's current one, checked on
//! its own: the attempt's receipt, a later run of the same revision, archival
//! of that revision, and a run whose own record is incomplete.

use super::*;
use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX};

use MergeIntentRepairEvidenceGap as Gap;

const PR: &str = "https://github.com/example/repo/pull/42";

// The commits of mono#5153, in the order the PR reached them.
const APPROVED: &str = "5a2c749000000000000000000000000000000000";
const RESOLVED: &str = "81ce52b000000000000000000000000000000000";
const FIX_1: &str = "faecbb7000000000000000000000000000000000";
const FIX_2: &str = "1d2b125000000000000000000000000000000000";
const FIX_3: &str = "beee482000000000000000000000000000000000";
const FIX_4: &str = "c38128a000000000000000000000000000000000";
/// A commit no repair pushed.
const OUTSIDE: &str = "0ff51de000000000000000000000000000000000";

struct Fixture {
    db: WorkDb,
    product: String,
    task: String,
    intent: MergeIntent,
}

/// One automatic fix: its attempt row and the revision that carries it out.
struct Fix {
    table: &'static str,
    attempt: String,
    revision: String,
}

/// A chore in review on [`PR`] with a standing merge request approved at
/// [`APPROVED`].
fn fixture() -> Fixture {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Repair evidence");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [&task.id, APPROVED])
        .unwrap();
    let intent = db.record_merge_intent(&task.id, PR, Some(APPROVED)).unwrap();
    // The request predates everything the test goes on to record.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 100 WHERE id = ?1",
            [&intent.id],
        )
        .unwrap();
    let intent = db.active_merge_intent(&task.id, PR).unwrap().unwrap();
    Fixture {
        db,
        product: product.id,
        task: task.id,
        intent,
    }
}

impl Fixture {
    fn accounts_for(&self, head: &str) -> bool {
        self.db.merge_intent_repaired_head(&self.intent, head).unwrap()
    }

    fn gap(&self, head: &str) -> Option<Gap> {
        self.db.merge_intent_repair_evidence_gap(&self.intent, head).unwrap()
    }

    fn revision(&self, created_via: String) -> String {
        self.db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.task)
                    .description("Repair the PR")
                    .created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap()
            .id
    }

    /// A CI fix started when the PR was at `trigger`.
    fn ci_fix(&self, trigger: &str) -> Fix {
        let attempt = self
            .db
            .insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&self.product)
                    .work_item_id(&self.task)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(trigger)
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("pr_branch_ci")
                    .build(),
            )
            .unwrap()
            .unwrap()
            .id;
        let revision = self.revision(format!("{CREATED_VIA_CI_FIX_PREFIX}{attempt}"));
        self.db
            .set_ci_remediation_revision_task_id(&attempt, &revision)
            .unwrap();
        Fix {
            table: "ci_remediations",
            attempt,
            revision,
        }
    }

    /// A conflict resolution started when the PR was at `before`.
    fn conflict_fix(&self, before: &str) -> Fix {
        let attempt = self
            .db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&self.product)
                    .work_item_id(&self.task)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .head_sha_before(before)
                    .build(),
            )
            .unwrap()
            .unwrap()
            .id;
        let revision = self.revision(format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{attempt}"));
        self.db
            .set_conflict_resolution_revision_task_id(&attempt, &revision)
            .unwrap();
        Fix {
            table: "conflict_resolutions",
            attempt,
            revision,
        }
    }

    /// The merge poller sees `head` on the PR and retires the CI attempt on
    /// it, whether or not the revision has finished.
    fn retire_on(&self, fix: &Fix, head: &str) {
        self.db
            .mark_ci_remediation_abandoned_with_head(&fix.attempt, "new_head_sha_inflight", Some(head))
            .unwrap()
            .unwrap();
    }

    /// The commit the attempt row itself holds.
    fn receipt(&self, fix: &Fix) -> Option<String> {
        self.db
            .connect()
            .unwrap()
            .query_row(
                &format!("SELECT head_sha_after FROM {} WHERE id = ?1", fix.table),
                [&fix.attempt],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A run of the fix's revision, dispatched when the PR was at `before`.
    fn start(&self, fix: &Fix, before: Option<&str>) -> String {
        // A revision is dispatched again from `todo`.
        self.db
            .connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&fix.revision])
            .unwrap();
        let run = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&fix.revision)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
            .id;
        if let Some(before) = before {
            self.db.set_execution_pr_head_before(&run, before).unwrap();
        }
        run
    }

    /// The run's transport reports `before` → `after`, recorded at `at`.
    fn push_at(&self, run: &str, before: &str, after: &str, at: i64) -> Result<Option<ExecutionVerifiedPush>> {
        let push = self.db.record_verified_execution_ref_update(run, PR, before, after)?;
        self.db.connect()?.execute(
            "UPDATE execution_verified_pushes SET recorded_at = ?3 WHERE execution_id = ?1 AND head_after = ?2",
            rusqlite::params![run, after, at],
        )?;
        Ok(push)
    }

    /// The run publishes `after` and completes.
    fn complete(&self, run: &str, after: &str) {
        self.db
            .record_worker_pr_completion(run, PR, Some(after), None, WorkerPrCompletionTarget::InReview, None)
            .unwrap()
            .unwrap();
    }

    /// A whole run: dispatched at `before`, completed at `after`.
    fn run(&self, fix: &Fix, before: &str, after: &str) -> String {
        let run = self.start(fix, Some(before));
        self.complete(&run, after);
        run
    }

    /// Normal archival of the fix's revision, as the engine does once its
    /// parent no longer needs it.
    fn archive(&self, fix: &Fix) {
        let archived = crate::chain_helpers::archive_revision_task_as_actor(
            &self.db.connect().unwrap(),
            &mut crate::event_publish::PendingEvents::new(),
            &fix.revision,
            &now_string(),
            crate::chain_helpers::ArchiveProvenance::new("test", "parent moved on"),
            "engine",
        )
        .unwrap();
        assert_eq!(archived, 1, "the revision was live and is now archived");
    }

    /// A completed `pr_review:` findings revision that pushed `before` → `after`.
    fn findings_run(&self, before: &str, after: &str) {
        let revision = self.revision(format!("{CREATED_VIA_PR_REVIEW_PREFIX}prp_findings"));
        let run = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
            .id;
        self.db.set_execution_pr_head_before(&run, before).unwrap();
        self.complete(&run, after);
        self.db
            .connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision])
            .unwrap();
    }
}

// The attempt's own receipt.

#[test]
fn an_attempt_receipt_accounts_for_the_commit_it_names_and_no_other() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);

    assert!(f.accounts_for(FIX_1));
    assert_eq!(f.gap(FIX_1), None);
    assert!(!f.accounts_for(OUTSIDE));
}

// The retry chain.

/// The poller retires the attempt on the revision's first push. The revision
/// runs again and pushes a second commit, which only that run records.
#[test]
fn a_later_run_of_a_retired_fix_accounts_for_what_it_pushed() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_1, FIX_2);

    assert_eq!(
        f.receipt(&fix).as_deref(),
        Some(FIX_1),
        "the attempt keeps the commit it was retired on"
    );
    assert!(f.accounts_for(FIX_2), "the run's own record shows the push");
    assert_eq!(f.gap(FIX_2), None);
}

/// A fix marked failed proves nothing by its status, but a later run of its
/// revision that completes a push carries its own record.
#[test]
fn a_failed_fix_whose_revision_later_pushes_accounts_for_that_push() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let first = f.start(&fix, Some(APPROVED));
    f.db.mark_ci_remediation_failed(&fix.attempt, "no_push_no_classification")
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&first, "gave up").unwrap();
    assert!(!f.accounts_for(FIX_1));

    f.run(&fix, APPROVED, FIX_1);

    assert!(f.accounts_for(FIX_1));
}

#[test]
fn a_conflict_resolution_run_again_accounts_for_its_later_push() {
    let f = fixture();
    let fix = f.conflict_fix(APPROVED);
    f.db.mark_conflict_resolution_succeeded(&fix.attempt, Some(RESOLVED))
        .unwrap();
    f.run(&fix, RESOLVED, FIX_1);

    assert_eq!(f.receipt(&fix).as_deref(), Some(RESOLVED));
    assert!(f.accounts_for(FIX_1));
}

// Archive visibility.

#[test]
fn archiving_the_repair_revision_hides_nothing_it_pushed() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_1, FIX_2);
    f.archive(&fix);

    assert!(f.accounts_for(FIX_1), "the attempt's receipt survives archival");
    assert!(f.accounts_for(FIX_2), "and so does the later run's record");
}

// The recorded shape of mono#5153.

#[test]
fn every_repair_of_a_long_chain_is_accounted_for_after_archival() {
    let f = fixture();
    let conflict = f.conflict_fix(APPROVED);
    f.run(&conflict, APPROVED, RESOLVED);
    f.db.mark_conflict_resolution_succeeded(&conflict.attempt, Some(RESOLVED))
        .unwrap();

    let first = f.ci_fix(RESOLVED);
    let run = f.start(&first, Some(RESOLVED));
    f.retire_on(&first, FIX_1);
    f.complete(&run, FIX_1);

    // The second CI fix needs three runs. The first fails after pushing, the
    // next is orphaned after pushing and records nothing, and the poller
    // retires the attempt on that push before the last run starts.
    let second = f.ci_fix(FIX_1);
    let failed = f.start(&second, Some(FIX_1));
    f.db.record_execution_pr_head_after(&failed, FIX_2).unwrap();
    f.db.record_worker_failure(&failed, "checks still failing").unwrap();
    let orphan = f.start(&second, Some(FIX_2));
    f.db.mark_execution_orphaned(&orphan, "provider limit").unwrap();
    f.retire_on(&second, FIX_3);
    f.run(&second, FIX_3, FIX_4);
    f.archive(&second);

    assert_eq!(f.receipt(&second).as_deref(), Some(FIX_3));
    assert!(f.accounts_for(FIX_4));
    assert_eq!(f.gap(FIX_4), None);
}

// Outputs that are missing.

/// An orphaned run that recorded no commit is harmless when another record
/// covers the head, and proves nothing when none does.
#[test]
fn an_orphaned_run_without_a_commit_accounts_for_nothing() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    let orphan = f.start(&fix, Some(FIX_1));
    f.db.mark_execution_orphaned(&orphan, "provider limit").unwrap();

    assert!(f.accounts_for(FIX_1), "the receipt is unaffected by the orphan");
    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(
        f.gap(OUTSIDE),
        Some(Gap::Unrecorded {
            last_recorded: Some(FIX_1.into()),
            runs_without_commit: 1,
        })
    );
}

#[test]
fn a_run_with_no_starting_commit_does_not_account_for_where_it_finished() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    let run = f.start(&fix, None);
    f.complete(&run, OUTSIDE);

    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(f.gap(OUTSIDE), Some(Gap::RunStartMissing));
}

/// Someone else pushed before the run started; the run changed nothing and
/// finished on the commit it found.
#[test]
fn a_run_that_found_the_commit_already_there_does_not_account_for_it() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, OUTSIDE, OUTSIDE);

    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(f.gap(OUTSIDE), Some(Gap::RunDidNotMoveHead));
}

/// The engine rewrote the run's starting commit to a push it attributed to
/// another worker, so the run's record no longer spans only its own work.
#[test]
fn a_run_whose_starting_commit_was_replaced_does_not_account_for_its_finish() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    let run = f.start(&fix, Some(FIX_1));
    f.db.set_execution_pr_head_before(&run, OUTSIDE).unwrap();
    f.db.mark_execution_pr_head_baseline_absorbed(&run).unwrap();
    f.complete(&run, FIX_2);

    assert!(!f.accounts_for(FIX_2));
    assert_eq!(f.gap(FIX_2), Some(Gap::RunStartReplaced));
}

#[test]
fn a_run_that_did_not_complete_does_not_account_for_a_commit_it_recorded() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    let run = f.start(&fix, Some(FIX_1));
    f.db.record_execution_pr_head_after(&run, FIX_2).unwrap();
    f.db.record_worker_failure(&run, "checks still failing").unwrap();

    assert!(!f.accounts_for(FIX_2));
    assert_eq!(f.gap(FIX_2), Some(Gap::RunNotCompleted));
}

/// A push recorded before the PR last left the merge queue cannot cover a
/// change made since, exactly as for an attempt's receipt.
#[test]
fn a_record_older_than_the_last_queue_departure_does_not_account_for_the_head() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_1, FIX_2);
    assert!(f.accounts_for(FIX_2));

    let later = now_string().parse::<i64>().unwrap() + 60;
    f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "failed_checks", later, Some(FIX_2))
        .unwrap();

    assert!(!f.accounts_for(FIX_2));
    assert_eq!(f.gap(FIX_2), Some(Gap::RecordOutdated));
}

#[test]
fn a_failed_fix_that_never_pushed_names_the_failed_attempt() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let run = f.start(&fix, None);
    f.db.mark_ci_remediation_failed(&fix.attempt, "no_push_no_classification")
        .unwrap()
        .unwrap();
    // The run finishes on whatever the PR holds, which someone else pushed.
    f.complete(&run, OUTSIDE);

    assert_eq!(f.receipt(&fix).as_deref(), Some(OUTSIDE));
    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(f.gap(OUTSIDE), Some(Gap::RunStartMissing));

    // Without the run's record, only the failed attempt names the commit.
    f.db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET pr_head_after = NULL WHERE id = ?1", [&run])
        .unwrap();
    assert_eq!(f.gap(OUTSIDE), Some(Gap::AttemptFailed));
}

// A real edit from outside.

#[test]
fn a_push_after_the_last_repair_is_reported_against_the_last_recorded_commit() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_1, FIX_2);
    f.archive(&fix);

    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(
        f.gap(OUTSIDE),
        Some(Gap::Unrecorded {
            last_recorded: Some(FIX_2.into()),
            runs_without_commit: 0,
        })
    );
}

/// With no repair started there is no chain for a link to be missing from:
/// the caller reports a change without an automatic fix instead.
#[test]
fn a_request_with_no_repairs_has_no_missing_link() {
    let f = fixture();

    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(f.gap(OUTSIDE), None);
}

/// A repair for another request on the same PR is not this request's
/// evidence.
/// A conflict fix that was put off never started a repair, so there is no
/// chain for a link to be missing from.
#[test]
fn a_deferred_fix_is_not_a_repair_with_a_missing_link() {
    let f = fixture();
    f.db.record_conflict_deferral(
        ConflictResolutionInsertInput::builder()
            .product_id(&f.product)
            .work_item_id(&f.task)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .base_branch("main")
            .head_sha_before(APPROVED)
            .build(),
    )
    .unwrap();

    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(f.gap(OUTSIDE), None);
}

#[test]
fn a_repair_from_before_the_request_is_not_its_evidence() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_1, FIX_2);
    f.db.connect()
        .unwrap()
        .execute(
            &format!(
                "UPDATE {} SET created_at = CAST(?2 AS INTEGER) - 1 WHERE id = ?1",
                fix.table
            ),
            [&fix.attempt, &f.intent.requested_at],
        )
        .unwrap();

    assert!(!f.accounts_for(FIX_2));
    assert_eq!(f.gap(FIX_2), None, "no repair belongs to this request");
}

// What the owner reads.

#[test]
fn a_missing_link_is_a_sentence_about_short_commits() {
    let unrecorded = Gap::Unrecorded {
        last_recorded: Some(FIX_3.into()),
        runs_without_commit: 1,
    };
    assert_eq!(
        unrecorded.sentence(FIX_4),
        "Missing link: no automatic fix recorded pushing c38128a. The last commit a fix recorded is beee482. 1 repair run ended without recording a commit."
    );
    let bare = Gap::Unrecorded {
        last_recorded: None,
        runs_without_commit: 0,
    };
    assert_eq!(
        bare.sentence(FIX_4),
        "Missing link: no automatic fix recorded pushing c38128a."
    );
    assert_eq!(
        Gap::RunStartMissing.sentence(FIX_4),
        "Missing link: a repair run finished at c38128a but recorded no starting commit, so nothing shows that the run pushed it."
    );
}

#[test]
fn an_outside_start_before_retry_does_not_join_the_approved_chain() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, OUTSIDE, FIX_2);
    f.archive(&fix);

    assert!(!f.accounts_for(FIX_2));
    assert_eq!(f.gap(FIX_2), Some(Gap::RunStartUnaccounted { start: OUTSIDE.into() }));
}

#[test]
fn later_runs_must_connect_through_every_intermediate_run() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_1, FIX_2);
    f.run(&fix, FIX_2, FIX_3);
    assert!(f.accounts_for(FIX_3));

    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_before = ?1 WHERE pr_head_after = ?2",
            [OUTSIDE, FIX_2],
        )
        .unwrap();
    assert!(!f.accounts_for(FIX_3));
    assert_eq!(f.gap(FIX_3), Some(Gap::RunStartUnaccounted { start: FIX_2.into() }));
}

#[test]
fn cyclic_run_records_do_not_manufacture_an_approved_start() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.retire_on(&fix, FIX_1);
    f.run(&fix, FIX_3, FIX_2);
    f.run(&fix, FIX_2, FIX_3);
    assert!(!f.accounts_for(FIX_3));
}

#[test]
fn a_findings_revision_links_the_automatic_repair_chain() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    f.run(&fix, APPROVED, FIX_1);
    f.db.mark_ci_remediation_succeeded(&fix.attempt, Some(FIX_1)).unwrap();
    f.findings_run(FIX_1, FIX_2);
    assert!(f.accounts_for(FIX_2), "a completed findings revision is a durable link");
    assert_eq!(f.gap(FIX_2), None);

    let later = f.ci_fix(FIX_2);
    f.run(&later, FIX_2, FIX_3);
    f.db.mark_ci_remediation_succeeded(&later.attempt, Some(FIX_3)).unwrap();
    assert!(
        f.accounts_for(FIX_3),
        "a later CI repair walks through the findings revision"
    );
    assert_eq!(f.gap(FIX_3), None);
}

#[test]
fn a_failed_repair_run_with_verified_pushes_accounts_for_its_multi_push_chain() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let run = f.start(&fix, Some(APPROVED));
    let requested: i64 = f.intent.requested_at.parse().unwrap();

    // First verified push happens before any Stop baseline absorption.
    let first = f.push_at(&run, APPROVED, FIX_1, requested + 5).unwrap().unwrap();
    assert_eq!(first.head_before.as_deref(), Some(APPROVED));
    assert!(!first.start_replaced);

    // Even if Stop later overwrites `pr_head_before` with the run's own push,
    // subsequent verified pushes chain from the run's prior verified push.
    f.db.set_execution_pr_head_before(&run, FIX_1).unwrap();
    f.db.mark_execution_pr_head_baseline_absorbed(&run).unwrap();
    let second = f.push_at(&run, FIX_1, FIX_2, requested + 10).unwrap().unwrap();
    assert_eq!(second.head_before.as_deref(), Some(FIX_1));
    assert!(!second.start_replaced);

    let third = f.push_at(&run, FIX_2, FIX_3, requested + 15).unwrap().unwrap();
    assert_eq!(third.head_before.as_deref(), Some(FIX_2));
    assert!(!third.start_replaced);

    f.retire_on(&fix, FIX_1);
    f.db.record_worker_failure(&run, "marked failed after pushing").unwrap();

    assert!(f.accounts_for(FIX_3));
    assert_eq!(f.gap(FIX_3), None);

    // Turning the kill switch off restores the completed-only requirement.
    f.db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
    assert!(!f.accounts_for(FIX_3));
    assert!(f.gap(FIX_3).is_some());

    f.db.set_merge_intent_failed_repair_push_evidence(true).unwrap();
    assert!(f.accounts_for(FIX_3));
}

/// A conflict repair has to rebase, so the head it pushes does not descend from
/// the one it replaces.
#[test]
fn a_failed_conflict_repair_accounts_for_the_head_its_rewrite_push_reported() {
    let f = fixture();
    let fix = f.conflict_fix(APPROVED);
    let run = f.start(&fix, Some(APPROVED));
    f.db.record_verified_execution_ref_update(&run, PR, APPROVED, RESOLVED)
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_failed(&fix.attempt, "worker_failed")
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&run, "failed after the rewrite push")
        .unwrap();

    assert!(f.accounts_for(RESOLVED));
    assert_eq!(f.gap(RESOLVED), None);
    assert!(!f.accounts_for(OUTSIDE));
}

#[test]
fn a_person_push_after_a_verified_failed_repair_is_not_accounted_for() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let run = f.start(&fix, Some(APPROVED));
    let requested: i64 = f.intent.requested_at.parse().unwrap();
    f.push_at(&run, APPROVED, FIX_1, requested + 5).unwrap().unwrap();
    f.db.mark_ci_remediation_failed(&fix.attempt, "worker_failed")
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&run, "crashed after pushing").unwrap();

    assert!(f.accounts_for(FIX_1));
    assert!(!f.accounts_for(OUTSIDE));
    assert_eq!(
        f.gap(OUTSIDE),
        Some(Gap::Unrecorded {
            last_recorded: Some(FIX_1.into()),
            runs_without_commit: 0,
        })
    );
}

#[test]
fn a_verified_push_older_than_queue_departure_is_outdated() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let run = f.start(&fix, Some(APPROVED));
    let requested: i64 = f.intent.requested_at.parse().unwrap();
    f.push_at(&run, APPROVED, FIX_1, requested + 5).unwrap().unwrap();
    f.db.mark_ci_remediation_failed(&fix.attempt, "worker_failed")
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&run, "failed after push").unwrap();
    f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "failed_checks", requested + 20, None)
        .unwrap();

    assert!(!f.accounts_for(FIX_1));
    assert_eq!(f.gap(FIX_1), Some(Gap::RecordOutdated));
}

#[test]
fn broken_chain_identifies_the_failed_run_id_status_and_missing_record() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let failed_run = f.start(&fix, Some(APPROVED));
    f.db.record_execution_pr_head_after(&failed_run, FIX_1).unwrap();
    f.db.mark_ci_remediation_failed(&fix.attempt, "worker_failed")
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&failed_run, "failed without verified push")
        .unwrap();

    let direct =
        f.db.merge_intent_broken_repair_chain(&f.intent, FIX_1)
            .unwrap()
            .unwrap();
    assert_eq!(direct.gap, Gap::RunNotCompleted);
    assert_eq!(direct.broken_link_gap, Gap::RunNotCompleted);
    assert_eq!(direct.run_id.as_deref(), Some(failed_run.as_str()));
    assert_eq!(direct.run_status.as_deref(), Some("failed"));
    assert_eq!(direct.broken_at_head, FIX_1);

    // When a later completed run starts from FIX_1 and pushes FIX_2, the chain
    // breaks at `failed_run`'s unverified link at FIX_1.
    let _later_run = f.run(&fix, FIX_1, FIX_2);
    let chained =
        f.db.merge_intent_broken_repair_chain(&f.intent, FIX_2)
            .unwrap()
            .unwrap();
    assert_eq!(chained.gap, Gap::RunStartUnaccounted { start: FIX_1.into() });
    assert_eq!(chained.broken_link_gap, Gap::RunNotCompleted);
    assert_eq!(chained.run_id.as_deref(), Some(failed_run.as_str()));
    assert_eq!(chained.run_status.as_deref(), Some("failed"));
    assert_eq!(chained.broken_at_head, FIX_1);
}

#[test]
fn cyclic_failed_findings_pushes_terminate_without_an_approved_start() {
    let f = fixture();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = NULL WHERE id = ?1", [&f.task])
        .unwrap();
    let revision = f.revision(format!("{CREATED_VIA_PR_REVIEW_PREFIX}cycle"));
    let run =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap()
        .id;
    f.db.set_execution_pr_head_before(&run, FIX_1).unwrap();
    let at = f.intent.requested_at.parse::<i64>().unwrap() + 5;
    f.push_at(&run, FIX_1, FIX_2, at).unwrap().unwrap();
    f.push_at(&run, FIX_2, FIX_1, at + 1).unwrap().unwrap();
    f.db.record_worker_failure(&run, "failed after reverting push").unwrap();
    assert!(!f.db.merge_intent_review_fix_head_accounted(&f.intent, FIX_1).unwrap());
    assert!(!f.accounts_for(FIX_2));
}

#[test]
fn review_scope_revision_fallback_is_valid_with_push_evidence_disabled() {
    let f = fixture();
    f.db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
    assert!(
        f.db.active_merge_remediation_review_scope(&f.task, PR, OUTSIDE, None)
            .unwrap()
            .is_none()
    );
    let revision = f.revision(format!("{CREATED_VIA_CI_FIX_PREFIX}scope"));
    let scope =
        f.db.active_merge_remediation_review_scope(&f.task, PR, OUTSIDE, Some(&revision))
            .unwrap();
    assert!(scope.is_some());
}

#[test]
fn transport_before_is_preserved_when_the_root_observation_invalidates_the_chain() {
    let f = fixture();
    let fix = f.ci_fix(APPROVED);
    let run = f.start(&fix, Some(APPROVED));
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [&f.task, OUTSIDE])
        .unwrap();
    let push =
        f.db.record_verified_execution_ref_update(&run, PR, APPROVED, FIX_1)
            .unwrap()
            .unwrap();
    assert_eq!(push.head_before.as_deref(), Some(APPROVED));
    assert_eq!(push.head_after, FIX_1);
    assert!(push.start_replaced);
    f.db.record_worker_failure(&run, "outside observation invalidates the chain")
        .unwrap();
    assert!(!f.accounts_for(FIX_1));
}
