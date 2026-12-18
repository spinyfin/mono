//! A findings revision pushes a new head and the PR is reviewed again, on a PR
//! the merge poller is not probing in full (a product other than the selected
//! one, say), so the only live observation of the new head is the one the
//! verdict apply makes. The card must follow the new head's verdict: a clean
//! re-review leaves AI Review and reaches Ready once CI is known for that
//! head, and new findings show as the new head's findings with a new revision.

use boss_protocol::{ReviewSection, Task, TaskStatus, WorkItem};

use super::review_verdict_apply_tests::{stage_clean_verdict_with_key, stage_findings_verdict};
use super::*;
use crate::test_support::{apply_review_verdict, create_test_product, open_db};
use crate::work::{FakePrStateChecker, PrOpenState};
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus};

const HEAD_A: &str = "head-a";
const HEAD_B: &str = "head-b";

fn card(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a task, got {other:?}"),
    }
}

fn stored_head_and_ci(db: &WorkDb, id: &str) -> (Option<String>, Option<String>) {
    raw(db)
        .query_row(
            "SELECT pr_head_sha, ci_required_state FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// Every reviewer and supervisor run of `root_id` has stopped, as they have by
/// the time a verdict is on the card.
fn finish_review_runs(db: &WorkDb, root_id: &str) {
    raw(db)
        .execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE work_item_id = ?1 AND kind = 'pr_review' AND status != 'completed'",
            [root_id],
        )
        .unwrap();
}

fn checker_at(head: &str) -> FakePrStateChecker {
    FakePrStateChecker::always(PrOpenState::Open).with_head_sha(head)
}

/// An in-review PR the poller last observed at [`HEAD_A`] with green CI, whose
/// review of that head reported findings. Returns `(root_id, revision_id)`.
fn findings_at_head_a(db: &WorkDb) -> (String, String) {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "PR owner").id;
    bind_open_pr(db, &root);
    raw(db)
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD_A],
        )
        .unwrap();
    let (_, proposal) = stage_findings_verdict(db, &root, HEAD_A);
    let revision = apply_review_verdict(db, &proposal, &checker_at(HEAD_A))
        .unwrap()
        .expect("findings on an open PR mint a revision");
    finish_review_runs(db, &root);
    let before = card(db, &root);
    assert_eq!(before.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    (root, revision)
}

/// The findings revision's run pushed [`HEAD_B`] and ended; it is held
/// `active` until a review of that push lands. The poller never saw the push,
/// so the owner's stored head is still [`HEAD_A`].
fn revision_pushes_head_b(db: &WorkDb, revision: &str) {
    let run = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.to_owned())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = raw(db);
    conn.execute(
        "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1 AND id != ?2",
        params![revision, run.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&run.id],
    )
    .unwrap();
    db.set_revision_stop_contributed_head(&run.id, HEAD_B).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
        params![revision, PR_URL],
    )
    .unwrap();
}

#[tokio::test]
async fn clean_rereview_of_the_revision_head_leaves_ai_review_and_reaches_ready() {
    let (_dir, db) = open_db();
    let (root, revision) = findings_at_head_a(&db);
    revision_pushes_head_b(&db, &revision);
    assert_eq!(stored_head_and_ci(&db, &root).0.as_deref(), Some(HEAD_A));

    let (_, proposal) = stage_clean_verdict_with_key(&db, &root, HEAD_B, "verdict-2");
    apply_review_verdict(&db, &proposal, &checker_at(HEAD_B)).unwrap();
    finish_review_runs(&db, &root);

    // The apply confirmed HEAD_B is the live head, so the owner now records it.
    // CI was only ever reported for HEAD_A, so it is unknown for HEAD_B.
    assert_eq!(stored_head_and_ci(&db, &root), (Some(HEAD_B.to_owned()), None));
    assert_eq!(card(&db, &revision).status, TaskStatus::InReview);
    let after = card(&db, &root);
    // Clean, waiting only on CI: not AI Review, and not the previous findings.
    assert_eq!(after.ai_review_state.as_deref(), Some("reviewed_clean_pending"));
    let badge = after.ai_review_badge.as_ref().expect("a reviewed card carries a badge");
    assert!(badge.findings_markdown.is_none(), "{badge:?}");
    assert_eq!(badge.last_review.as_ref().unwrap().reviewed_sha, HEAD_B, "{badge:?}");
    assert_eq!(after.review_section, Some(ReviewSection::Pending));

    // Keep a different product active and drive the actual tier selection and full probe.
    let active_product = crate::test_support::create_test_product_named(&db, "Other");
    let state = crate::merge_poller::PassState::default();
    state.set_active_products(Some(std::collections::HashSet::from([active_product.id])));
    let probe = crate::merge_poller::tests::StubProbe::new();
    probe.set_with_base_head(
        PR_URL,
        crate::merge_poller::PrLifecycleState::Open(crate::merge_poller::OpenPrStatus {
            ci: crate::merge_poller::OpenPrCiStatus::InFlight,
            ..crate::merge_poller::OpenPrStatus::clean()
        }),
        "base",
        HEAD_B,
    );
    crate::merge_poller::run_one_pass_tracked(
        &db,
        probe.as_ref(),
        &crate::merge_poller::test_support::RecordingPublisher::default(),
        crate::merge_poller::SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        std::time::Duration::MAX,
    )
    .await;
    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_B.to_owned()), Some("in_progress".to_owned()))
    );
    let pending = card(&db, &root);
    assert_eq!(pending.ai_review_state.as_deref(), Some("reviewed_clean_pending"));
    assert_eq!(pending.review_section, Some(ReviewSection::Pending));
    assert!(!pending.ready_for_review);
    assert!(
        db.list_reviewed_heads_awaiting_ci()
            .unwrap()
            .iter()
            .any(|row| row.work_item_id == root)
    );
    assert_eq!(probe.call_count(PR_URL), 1);

    // Reuse the pass state: the in-progress head must still receive a full CI probe.
    probe.set_with_base_head(
        PR_URL,
        crate::merge_poller::PrLifecycleState::Open(crate::merge_poller::OpenPrStatus::clean()),
        "base",
        HEAD_B,
    );
    crate::merge_poller::run_one_pass_tracked(
        &db,
        probe.as_ref(),
        &crate::merge_poller::test_support::RecordingPublisher::default(),
        crate::merge_poller::SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        std::time::Duration::MAX,
    )
    .await;
    assert_eq!(probe.call_count(PR_URL), 2);
    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_B.to_owned()), Some("success".to_owned()))
    );
    let ready = card(&db, &root);
    assert_eq!(ready.ai_review_state.as_deref(), Some("reviewed_all_clear"));
    assert_eq!(ready.review_section, Some(ReviewSection::Ready));
    assert!(ready.ready_for_review);
}

#[test]
fn rereview_of_the_revision_head_with_new_findings_shows_them_with_a_new_revision() {
    let (_dir, db) = open_db();
    let (root, first_revision) = findings_at_head_a(&db);
    revision_pushes_head_b(&db, &first_revision);

    let (_, proposal) = stage_findings_verdict(&db, &root, HEAD_B);
    let second_revision = apply_review_verdict(&db, &proposal, &checker_at(HEAD_B))
        .unwrap()
        .expect("findings on the new head mint a revision");
    finish_review_runs(&db, &root);
    assert_ne!(second_revision, first_revision);

    assert_eq!(stored_head_and_ci(&db, &root).0.as_deref(), Some(HEAD_B));
    let after = card(&db, &root);
    assert_eq!(after.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    assert_eq!(
        after.ai_review_findings_revision_id.as_deref(),
        Some(second_revision.as_str())
    );
    let badge = after.ai_review_badge.as_ref().expect("a reviewed card carries a badge");
    assert_eq!(badge.last_review.as_ref().unwrap().reviewed_sha, HEAD_B, "{badge:?}");
    assert!(badge.findings_markdown.is_some(), "{badge:?}");
}

#[test]
fn verdict_apply_does_not_replace_a_head_the_poller_recorded_since() {
    let (_dir, db) = open_db();
    let (root, revision) = findings_at_head_a(&db);
    revision_pushes_head_b(&db, &revision);
    let (_, proposal) = stage_clean_verdict_with_key(&db, &root, HEAD_B, "verdict-2");
    let inputs = db.review_verdict_comparison(&proposal).unwrap();
    let observation = crate::work::ReviewVerdictObservation {
        head_observation_generation: db.pr_head_observation_generation(&root).unwrap(),
        inputs,
        freshness: Some(crate::work::PreMergeTargetFreshness::Current),
        deletions: Some(Vec::new()),
        severity_gate_bar: Default::default(),
        post_merge_pr_metadata_followup_completion: true,
    };
    db.test_apply_observed_review_verdict_proposal_before_commit(&proposal, &checker_at(HEAD_B), observation, || {
        // The force-push restores a previously reviewed SHA after the live check.
        db.set_pr_status_observation(&root, "mergeable", None, Some(HEAD_A), "2026-12-03T18:00:00Z")
            .unwrap();
        raw(&db)
            .execute("UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1", [&root])
            .unwrap();
    })
    .unwrap();

    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_A.to_owned()), Some("success".to_owned()))
    );
}

#[test]
fn stale_head_verdict_under_active_merge_request_records_live_head_and_queues_readmission() {
    for (has_merge_request, flag_enabled, expect_head_recorded) in
        [(false, true, false), (true, false, false), (true, true, true)]
    {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore_manual(&db, product.id, "Merge request stale-head target").id;
        bind_open_pr(&db, &root);
        raw(&db)
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
                 WHERE id = ?1",
                params![root, HEAD_A],
            )
            .unwrap();
        db.set_merge_request_current_head_review(flag_enabled).unwrap();
        if has_merge_request {
            db.record_merge_intent(&root, PR_URL, Some(HEAD_A)).unwrap();
        }
        // Suppose HEAD_B also already recorded `skipped_cycle_cap` before HEAD_A's batch landed.
        let writer = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(root.clone())
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        db.record_settled_review_skip(
            &writer.id,
            &root,
            Some(HEAD_B),
            crate::work::REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
            Some("head-0"),
            None,
        )
        .unwrap();
        let (_, proposal) = stage_clean_verdict_with_key(&db, &root, HEAD_A, "verdict-stale");

        let applied = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
            &db,
            &proposal,
            &checker_at(HEAD_B),
            &|_| Vec::new(),
            &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
        )
        .unwrap();
        finish_review_runs(&db, &root);

        let case = format!("has_merge_request={has_merge_request} flag_enabled={flag_enabled}");
        let outcome: String = raw(&db)
            .query_row(
                "SELECT gate_outcome FROM pr_review_verdicts WHERE proposal_id = ?1",
                [&proposal],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outcome, crate::work::REVIEW_GATE_OUTCOME_STALE_HEAD, "{case}");
        assert!(applied.remediation_id.is_none(), "{case}");

        if expect_head_recorded {
            assert_eq!(
                applied.changed_pr.as_ref().map(|p| p.pr_url.as_str()),
                Some(PR_URL),
                "{case}"
            );
            assert_eq!(
                stored_head_and_ci(&db, &root),
                (Some(HEAD_B.to_owned()), None),
                "{case}"
            );
            assert_eq!(
                card(&db, &root).ai_review_state.as_deref(),
                Some("not_reviewed"),
                "{case}"
            );
            assert_eq!(
                db.list_tasks_awaiting_pre_merge_review_admission()
                    .unwrap()
                    .into_iter()
                    .map(|c| c.task_id)
                    .collect::<Vec<_>>(),
                vec![root],
                "{case}"
            );
        } else {
            assert_eq!(
                stored_head_and_ci(&db, &root),
                (Some(HEAD_A.to_owned()), Some("success".to_owned())),
                "{case}"
            );
            // Even once the merge poller observes HEAD_B, `skipped_cycle_cap` suppresses readmission
            // when no merge request is active or when the feature flag is off.
            db.set_pr_status_observation(&root, "mergeable", None, Some(HEAD_B), "2026-12-21T18:00:00Z")
                .unwrap();
            assert!(
                db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty(),
                "{case}"
            );
        }
    }
}

#[test]
fn post_cap_findings_churn_under_active_merge_request_allows_one_fix_round_then_ends_intent() {
    let (_dir, db) = open_db();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(boss_feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG, true)
        .unwrap();
    let experiments = crate::review_verdict_apply_sweep::ReviewVerdictExperiments::new(flags)
        .with_max_review_cycles(1)
        .with_comment_poster(std::sync::Arc::new(|_, _| Ok(())));

    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "Post-cap findings bound").id;
    bind_open_pr(&db, &root);
    // Start already at the cycle cap (`review_cycle = 1`, `max_review_cycles = 1`) from an earlier head.
    raw(&db)
        .execute(
            "UPDATE tasks
             SET pr_head_sha = ?2, last_reviewed_sha = 'head-0', review_cycle = 1,
                 ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD_A],
        )
        .unwrap();
    db.record_merge_intent(&root, PR_URL, Some(HEAD_A)).unwrap();

    // First post-cap review on HEAD_A (`review_cycle` advances 1 -> 2) finds blocking defects:
    // the active merge request stays held (`waiting_for_review_fix`) across this one remediation round.
    let (_, first_proposal) = stage_findings_verdict(&db, &root, HEAD_A);
    let first_applied = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &first_proposal,
        &checker_at(HEAD_A),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap();
    finish_review_runs(&db, &root);
    let first_revision = first_applied
        .remediation_id
        .expect("first post-cap findings verdict mints a remediation revision");
    let held_intent = db
        .active_merge_intent(&root, PR_URL)
        .unwrap()
        .expect("active merge request stays held across the first post-cap findings revision");
    assert_eq!(
        held_intent.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
    );

    // The first findings revision pushes HEAD_B, and the second post-cap review (`review_cycle` 2 -> 3)
    // still finds blocking defects. Post-cap findings churn is now exhausted: the hold is released so
    // inserting the second revision ends the merge request (`invalidated` / `non_remediation_revision`).
    revision_pushes_head_b(&db, &first_revision);
    let (_, second_proposal) = stage_findings_verdict(&db, &root, HEAD_B);
    let second_applied = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &second_proposal,
        &checker_at(HEAD_B),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap();
    finish_review_runs(&db, &root);
    let second_revision = second_applied
        .remediation_id
        .expect("second findings verdict still mints its revision");
    assert_ne!(second_revision, first_revision);
    assert!(
        db.active_merge_intent(&root, PR_URL).unwrap().is_none(),
        "second post-cap findings round must end the held merge request instead of looping indefinitely"
    );
    let ended_intent = card(&db, &root)
        .merge_intent
        .expect("ended merge request remains visible on the card");
    assert_eq!(ended_intent.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended_intent.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
}

struct FailingCheckPrStateChecker {
    head_sha: String,
}

impl crate::work::PrStateChecker for FailingCheckPrStateChecker {
    fn check(&self, _pr_url: &str) -> anyhow::Result<PrOpenState> {
        anyhow::bail!("transient GitHub error checking PR open state")
    }

    fn inspect(&self, _pr_url: &str) -> anyhow::Result<crate::work::PrInspect> {
        Ok(crate::work::PrInspect {
            open_state: PrOpenState::Open,
            head_sha: Some(self.head_sha.clone()),
            head_ref_name: None,
        })
    }
}

#[test]
fn post_cap_findings_materialization_retry_after_transient_error_still_ends_intent() {
    let (_dir, db) = open_db();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(boss_feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG, true)
        .unwrap();
    let experiments = crate::review_verdict_apply_sweep::ReviewVerdictExperiments::new(flags)
        .with_max_review_cycles(1)
        .with_comment_poster(std::sync::Arc::new(|_, _| Ok(())));

    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "Post-cap atomic retry").id;
    bind_open_pr(&db, &root);
    raw(&db)
        .execute(
            "UPDATE tasks
             SET pr_head_sha = ?2, last_reviewed_sha = 'head-0', review_cycle = 1,
                 ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD_A],
        )
        .unwrap();
    db.record_merge_intent(&root, PR_URL, Some(HEAD_A)).unwrap();

    // First post-cap findings round holds the merge request across its revision.
    let (_, first_proposal) = stage_findings_verdict(&db, &root, HEAD_A);
    let first_revision = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &first_proposal,
        &checker_at(HEAD_A),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap()
    .remediation_id
    .expect("first post-cap findings verdict mints a revision");
    finish_review_runs(&db, &root);

    // Second post-cap findings round on HEAD_B fails transiently during materialisation.
    revision_pushes_head_b(&db, &first_revision);
    let (_, second_proposal) = stage_findings_verdict(&db, &root, HEAD_B);
    let failing_checker = FailingCheckPrStateChecker {
        head_sha: HEAD_B.to_owned(),
    };
    let err = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &second_proposal,
        &failing_checker,
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap_err();
    assert!(err.to_string().contains("transient GitHub error"), "{err:#}");

    // The failed materialisation must not have cleared the hold reason prematurely.
    let still_held = db
        .active_merge_intent(&root, PR_URL)
        .unwrap()
        .expect("merge request remains held until revision insertion commits");
    assert_eq!(
        still_held.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
    );

    // Retrying materialisation releases the hold atomically with the revision insert and ends the request.
    let retried = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &second_proposal,
        &checker_at(HEAD_B),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap();
    finish_review_runs(&db, &root);
    assert!(retried.remediation_id.is_some());
    assert!(
        db.active_merge_intent(&root, PR_URL).unwrap().is_none(),
        "retry after transient materialisation failure must still end the exhausted post-cap merge request"
    );
    let ended_intent = card(&db, &root)
        .merge_intent
        .expect("ended merge request remains visible on the card");
    assert_eq!(ended_intent.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended_intent.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
}

#[test]
fn retry_after_materialization_does_not_write_superseding_head_into_pr_head_sha() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "Retry with superseding head").id;
    bind_open_pr(&db, &root);
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD_A],
        )
        .unwrap();
    db.set_merge_request_current_head_review(false).unwrap();

    // Stage a findings verdict on HEAD_A and pre-materialise its revision to simulate an earlier
    // apply pass that created the revision and failed before committing the verdict bookkeeping.
    let (_, proposal) = stage_findings_verdict(&db, &root, HEAD_A);
    let created_via = format!("{}{proposal}", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX);
    let existing = db
        .create_review_finding_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&root)
                .name("Existing review findings")
                .description("Already materialised")
                .created_via(created_via)
                .reasoning(boss_protocol::ReasoningMode::Standard)
                .build(),
            &checker_at(HEAD_A),
            false,
        )
        .unwrap();

    // On retry, the PR has moved to HEAD_B (so `superseding_head = Some(HEAD_B)` while
    // `existing.is_some()` keeps `stale_head = false`). The non-stale branch must not write
    // the superseding head into `pr_head_sha`.
    let applied_id = apply_review_verdict(&db, &proposal, &checker_at(HEAD_B))
        .unwrap()
        .expect("retry returns the already-materialised revision");
    assert_eq!(applied_id, existing.id);
    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_A.to_owned()), Some("success".to_owned()))
    );
}

struct OverlappingHeadBAdmissionProbe {
    db: Arc<WorkDb>,
    root: String,
    pr_url: String,
    admitted: std::sync::Mutex<Option<(String, String, String)>>,
}

#[async_trait::async_trait]
impl boss_observation_contracts::MergeProbe for OverlappingHeadBAdmissionProbe {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<boss_observation_contracts::PrLifecycleProbe> {
        // While this sweep's probe for HEAD_A is in flight, a push lands HEAD_B
        // and an independent admission starts a review batch + pending verdict for HEAD_B.
        let mut guard = self.admitted.lock().unwrap();
        if guard.is_none() {
            let input = crate::work::ReviewBatchCreateInput::builder()
                .cycle_root_id(&self.root)
                .base_sha("base")
                .target_sha(HEAD_B)
                .pr_url(&self.pr_url)
                .pr_number(42)
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .single_reviewer_light(true)
                .classification(
                    boss_protocol::ReviewClassification::builder()
                        .changed_files(vec!["src/lib.rs".into()])
                        .complexity_flags(vec![])
                        .has_production_code(true)
                        .metadata_missing(vec![])
                        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                        .profile(boss_protocol::ReviewProfile::Standard)
                        .subsystem_buckets(vec!["engine".into()])
                        .additions(10)
                        .deletions(1)
                        .build(),
                )
                .build();
            let crate::work::ReviewBatchDispatch::Created { batch, executions } = self
                .db
                .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
                .unwrap()
            else {
                panic!("HEAD_B batch must be admitted");
            };
            let exec_id = executions[0].id.clone();
            let _ = self
                .db
                .start_execution_run_on_host_with_tmux_hosting(
                    &exec_id,
                    "review-1",
                    "repo-1",
                    "lease-b",
                    "ws-b",
                    "/tmp/ws-b",
                    "local",
                    true,
                )
                .unwrap();
            let payload = serde_json::json!({
                "batch_id": batch.id,
                "verdict": {
                    "batch_id": batch.id,
                    "pr_url": self.pr_url,
                    "target_sha": HEAD_B,
                    "phase": "pre_merge",
                    "summary": "Clean",
                    "revision_warranted": false,
                    "findings": [],
                    "contradictions": [],
                }
            })
            .to_string();
            let submitted = self
                .db
                .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                    execution_id: &exec_id,
                    work_item_id: &self.root,
                    kind: boss_protocol::ProposalKind::ReviewVerdict,
                    payload_json: &payload,
                    idempotency_key: "verdict-head-b",
                })
                .unwrap()
                .unwrap();
            *guard = Some((batch.id, exec_id, submitted.proposal.id));
        }
        // Now return the stale probe observation for HEAD_A.
        Ok(boss_observation_contracts::PrLifecycleProbe::builder()
            .url(pr_url)
            .state(boss_observation_contracts::PrLifecycleState::Open(
                boss_observation_contracts::OpenPrStatus::clean(),
            ))
            .base_ref_oid("base")
            .head_ref_oid(HEAD_A)
            .labels(vec![])
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build())
    }
}

#[tokio::test]
async fn stale_poll_for_head_a_cannot_retire_newer_batch_b_or_its_pending_verdict() {
    let (_dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "PR owner").id;
    bind_open_pr(&db, &root);
    // Start with no stored head yet (or an older head), then capture HEAD_A while
    // HEAD_B is independently admitted and started before HEAD_A is applied.
    raw(&db)
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [&root, HEAD_B])
        .unwrap();

    let publisher = Arc::new(crate::merge_poller::test_support::RecordingPublisher::default());
    let handler = crate::completion::WorkerCompletionHandler::new(
        db.clone(),
        Arc::new(crate::test_support::StubPrDetector::ok(None)),
        Arc::new(crate::test_support::FakeCubeClient::default()),
        publisher.clone(),
        Arc::new(crate::test_support::NoopPaneReleaser),
        Arc::new(crate::test_support::NoopProbeQueuer),
        crate::completion_adapters::completion_collaborators(),
    );
    let probe = OverlappingHeadBAdmissionProbe {
        db: db.clone(),
        root: root.clone(),
        pr_url: PR_URL.to_owned(),
        admitted: std::sync::Mutex::new(None),
    };
    let state = crate::merge_poller::PassState::new();
    crate::merge_poller::run_one_pass_tracked(
        db.as_ref(),
        &probe,
        publisher.as_ref(),
        crate::merge_poller::SweepHandlers {
            cube_client: None,
            completion_handler: Some(&handler),
            host: None,
            parked_ids: None,
        },
        &state,
        std::time::Duration::MAX,
    )
    .await;

    let (batch_b_id, exec_b_id, proposal_b_id) = probe
        .admitted
        .lock()
        .unwrap()
        .clone()
        .expect("probe must have admitted HEAD_B");
    assert_eq!(
        stored_head_and_ci(&db, &root).0.as_deref(),
        Some(HEAD_B),
        "stale probe for HEAD_A must not overwrite pr_head_sha"
    );
    assert_eq!(
        db.review_batch(&batch_b_id).unwrap().unwrap().status,
        boss_protocol::ReviewBatchStatus::Collecting,
        "stale probe for HEAD_A must not retire newer HEAD_B review batch"
    );
    assert_eq!(
        db.get_execution(&exec_b_id).unwrap().status,
        ExecutionStatus::Running,
        "stale probe for HEAD_A must not abandon HEAD_B reviewer"
    );
    assert_eq!(
        db.worker_proposal(&proposal_b_id).unwrap().unwrap().state,
        boss_protocol::ProposalState::Proposed,
        "stale probe for HEAD_A must not supersede HEAD_B pending verdict"
    );
}

