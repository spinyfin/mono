use super::helpers::*;

// ----- Phase 4 cutover: engine-triggered revision as the fix vehicle -----

#[tokio::test]
async fn detection_spawns_revision_and_stamps_attempt() {
    // A genuinely-new `fix`-kind CI failure creates a `kind=revision`
    // task (parent = chore, ci-fix provenance), stamps the ledger row's
    // `revision_task_id`, and creates NO bespoke ci_remediation
    // execution — the dormant path stays dormant and the row is hidden
    // from the rescue recovery query.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/100";
    let (product, chore) = make_in_review(&db, "C-rev-spawn", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    assert_eq!(attempt.status, "pending");
    assert_eq!(attempt.attempt_kind, "fix");
    let rev_id = attempt
        .revision_task_id
        .clone()
        .expect("the producer must stamp revision_task_id on the attempt");

    let revision = match db.get_work_item(&rev_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.parent_task_id.as_deref(), Some(chore.as_str()));
    assert_eq!(revision.created_via, format!("ci-fix:{}", attempt.id));
    assert_eq!(revision.description, "Fix failing CI: ci/test");

    // No bespoke ci_remediation execution: the revision rides the
    // reconcile loop's revision_implementation dispatch instead.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1 AND kind = ?2",
            rusqlite::params![&chore, "ci_remediation"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0, "cutover must not create a ci_remediation execution");

    // The revision-backed row is invisible to the dormant rescue path.
    assert!(
        db.list_stranded_ci_remediation_attempts().unwrap().is_empty(),
        "revision-backed attempt must be excluded from the rescue query",
    );
}

#[tokio::test]
async fn spawned_revision_inherits_critical_priority_from_chain_root() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/foo/bar/pull/101";
    let (product, chore) = make_in_review(&db, "C-rev-critical", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET priority = 'critical', critical_set_by = 'human', critical_set_at = '2026-10-29T00:00:00Z' WHERE id = ?1",
            rusqlite::params![chore],
        )
        .unwrap();
    let pub_ = Arc::new(RecordingPublisher::default());

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    let rev_id = attempt.revision_task_id.expect("revision_task_id must be set");
    let revision = match db.get_work_item(&rev_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(revision.priority, "critical");
    assert_eq!(
        revision.critical_set_by.as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
    );
    assert_eq!(revision.critical_set_at.as_deref(), Some("2026-10-29T00:00:00Z"));
}

#[tokio::test]
async fn spawned_revision_pins_standard_reasoning_regardless_of_chain_root() {
    // Engine-minted CI-fix revisions must classify by their own shape (the
    // failing check + log excerpt is attached — nothing to diagnose) rather
    // than inheriting the chain root's `reasoning`. Give the chain root
    // `investigation` and confirm the spawned revision still comes back
    // `standard`.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/103";
    let (product, chore) = make_in_review(&db, "C-rev-reasoning", pr);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET reasoning = 'investigation' WHERE id = ?1", [&chore])
        .unwrap();
    let pub_ = Arc::new(RecordingPublisher::default());

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    let rev_id = attempt
        .revision_task_id
        .clone()
        .expect("revision_task_id must be stamped");
    let revision = match db.get_work_item(&rev_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(
        revision.reasoning,
        Some(boss_protocol::ReasoningMode::Standard),
        "ci-fix revision must not inherit the investigation-shaped chain root"
    );
}

#[tokio::test]
async fn evidence_free_trunk_eviction_spawns_an_investigation_revision() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/104";
    let (product, chore) = make_in_review(&db, "C-trunk-reasoning", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let flipped = on_trunk_queue_eviction_detected(
        &db,
        crate::queue_ci_contract::test_context(pub_.as_ref()),
        &candidate(&product, &chore, pr),
        Some("feature-branch"),
        "entry-reasoning",
        "2026-09-03T00:00:00.000Z",
        &[],
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    let revision = match db
        .get_work_item(attempt.revision_task_id.as_deref().expect("revision must be created"))
        .unwrap()
    {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(
        revision.reasoning,
        Some(boss_protocol::ReasoningMode::Investigation),
        "an evidence-free queue eviction requires diagnosis rather than a pre-solved fix",
    );
}

#[tokio::test]
async fn detection_idempotent_does_not_double_spawn_revision() {
    // Re-firing on the same head sha reuses the existing attempt (whose
    // revision_task_id is already set) and spawns no second revision.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/101";
    let (product, chore) = make_in_review(&db, "C-rev-idem", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;
    // Reset to in_review so the second probe re-enters the primary flip
    // path with the same head sha (UNIQUE collision on the ledger).
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;

    let attempts = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert_eq!(attempts.len(), 1, "same head sha must not stack attempts");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let revisions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind = 'revision' AND parent_task_id = ?1",
            rusqlite::params![&chore],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(revisions, 1, "same head sha must not stack revisions");
}

#[tokio::test]
async fn retrigger_creates_bespoke_execution_and_no_revision() {
    // `retrigger` produces no commit, so it stays on the bespoke
    // ci_remediation execution kind (design Q6) and never spawns a
    // revision or consumes budget.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/102";
    let (product, chore) = make_in_review(&db, "C-retrigger", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // All-infra failures classify as `retrigger`.
    let infra = vec![failure("ci/flaky", "STARTUP_FAILURE")];
    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &infra,
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    assert_eq!(attempt.attempt_kind, "retrigger");
    assert!(
        attempt.revision_task_id.is_none(),
        "retrigger must not spawn a revision",
    );

    // Exactly one bespoke ci_remediation execution; no revision task.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let exec_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1 AND kind = 'ci_remediation'",
            rusqlite::params![&chore],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exec_count, 1, "retrigger must park a ci_remediation execution");
    let revisions: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks WHERE kind = 'revision'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(revisions, 0, "retrigger must not create a revision");

    // Retrigger does not consume the fix budget.
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
}

#[tokio::test]
/// Regression guard for PR #1404: a new CI-fix revision must
/// not spawn while a prior attempt's revision worker is still in flight (status
/// `todo` or `active`), even when the `ci_remediations` row was prematurely
/// retired by `ci_attempt_signal_cleared` (the originally-failing checks are
/// no longer in the failing set after a flaky re-trigger, while the worker has
/// not pushed a fix commit yet).
async fn detection_defers_when_prior_ci_fix_revision_still_in_flight() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/200";
    let (product, chore) = make_in_review(&db, "C-overlap-guard", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // Step 1: first CI failure on head-1 → attempt A, revision R1.
    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;
    assert!(flipped, "first detection must transition the chore");

    let attempt_a = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("attempt A must exist");
    let rev_id = attempt_a
        .revision_task_id
        .clone()
        .expect("revision_task_id must be stamped");

    // Step 2: simulate premature retirement of attempt A — the originally-
    // failing checks are no longer in the failure set (e.g. a re-triggered
    // flaky check now passes while R1's worker is still running with no push).
    db.mark_ci_remediation_succeeded(&attempt_a.id, None).unwrap();

    // Verify R1 is still `todo` (worker has not started yet / no push).
    let rev_task = match db.get_work_item(&rev_id).unwrap() {
        crate::work::WorkItem::Task(t) => t,
        other => panic!("expected task, got {other:?}"),
    };
    assert_eq!(
        rev_task.status,
        TaskStatus::Todo,
        "R1 must still be todo — worker has not pushed",
    );

    // Verify primary gate is now bypassed (no active ci_remediations row).
    assert!(
        db.active_ci_remediation_for_work_item(&chore).unwrap().is_none(),
        "primary gate bypassed: no active ci_remediations row",
    );

    // Step 3: chore moves back to in_review (as it would be after
    // unblock_for_revision on a CI that appears clean momentarily).
    db.update_work_item(
        &chore,
        crate::work::WorkItemPatch {
            status: Some("in_review".into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();

    // Step 4: CI is still failing (perhaps different checks). Without the
    // secondary pre-flight guard this would spawn a second revision while R1
    // is still in flight. With the guard, spawning must be deferred.
    let flipped2 = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"), // same head — same failing SHA
        &one_failure(),
    )
    .await;
    assert!(
        !flipped2,
        "second detection must be deferred while R1 is still in flight (todo)",
    );

    // Only one ci_remediations row and one revision must exist.
    let all_attempts = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert_eq!(all_attempts.len(), 1, "must not create a second attempt row");

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let revisions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind = 'revision' AND parent_task_id = ?1",
            rusqlite::params![&chore],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(revisions, 1, "must not spawn a second revision while R1 is active");
}

#[tokio::test]
/// After R1 pushes (moves to `in_review`) and CI fails on the pushed commit,
/// a new attempt IS allowed — the previous worker completed its job.
async fn detection_allowed_after_prior_revision_pushes() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/201";
    let (product, chore) = make_in_review(&db, "C-overlap-after-push", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // Step 1: first CI failure → attempt A, revision R1.
    on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-1"),
        &one_failure(),
    )
    .await;

    let attempt_a = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("attempt A");
    let rev_id = attempt_a.revision_task_id.clone().expect("revision_task_id");

    // Step 2: R1 pushes a commit (moves to in_review) and the
    // ci_remediations row is marked succeeded (CI went green momentarily,
    // then a new failure emerged on head-2).
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE work_item_id = ?1 AND kind = 'revision_implementation'",
            [&rev_id],
        )
        .unwrap();
    db.update_work_item(
        &rev_id,
        crate::work::WorkItemPatch {
            status: Some("in_review".into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
    db.mark_ci_remediation_succeeded(&attempt_a.id, Some("head-2")).unwrap();

    // Chore returns to in_review.
    db.update_work_item(
        &chore,
        crate::work::WorkItemPatch {
            status: Some("in_review".into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();

    // Step 3: CI is failing on head-2 (R1's pushed commit). R1 is in_review
    // (not todo/active), so the secondary guard must NOT defer — a new attempt
    // for head-2 is the correct outcome.
    assert!(
        !db.has_in_flight_ci_fix_revision(&chore).unwrap(),
        "R1 in in_review must not count as in-flight",
    );

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-2"),
        &one_failure(),
    )
    .await;
    assert!(
        flipped,
        "detection must proceed after R1 pushed — the prior worker completed its job",
    );

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let revisions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind = 'revision' AND parent_task_id = ?1",
            rusqlite::params![&chore],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(revisions, 2, "second revision must be spawned for the new CI failure");
}

const GRANTED_FAILED_CHECKS: &str = r#"[{"name":"buildkite/mono/bazel-build-test","conclusion":"FAILURE","target_url":"https://buildkite.com/foo/bar/builds/42#job","provider":"buildkite"}]"#;
const GRANTED_LOG_EXCERPT: &str = "thread 'permissions_tests' panicked at tools/boss/engine/driver/src/kiro/permissions_tests.rs:1274:\nOs { code: 7, kind: ArgumentListTooLong }";

fn seed_exhausted_ci(db: &WorkDb, product: &str, chore: &str, pr: &str) {
    for i in 1..=3 {
        let attempt = db
            .insert_ci_remediation(crate::work::CiRemediationInsertInput {
                product_id: product.to_owned(),
                work_item_id: chore.to_owned(),
                pr_url: pr.into(),
                pr_number: 4299,
                head_branch: "feature".into(),
                head_sha_at_trigger: format!("head-{i}"),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: GRANTED_FAILED_CHECKS.into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .expect("insert exhausted attempt");
        db.mark_ci_remediation_failed(&attempt.id, &format!("attempt {i} did not fix CI"))
            .unwrap();
        db.increment_ci_attempts_used(chore).unwrap();
        if i == 3 {
            db.set_ci_remediation_log_excerpt(&attempt.id, GRANTED_LOG_EXCERPT)
                .unwrap();
        }
    }
    db.mark_chore_blocked_ci_failure_exhausted(chore, pr)
        .unwrap()
        .expect("flip to exhausted");
}

#[tokio::test]
async fn grant_ci_fix_attempt_records_extra_attempt_and_seeds_brief() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4299";
    let (product, chore) = make_in_review(&db, "C-grant-extra", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let granted = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("grant");

    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 4);
    assert_eq!(db.count_granted_ci_attempts(&chore).unwrap(), 1);
    assert_eq!(
        granted.revision_task_id,
        granted.attempt.revision_task_id.clone().unwrap()
    );

    let revision = match db.get_work_item(&granted.revision_task_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(revision.kind, TaskKind::Revision);
    assert!(
        revision.description.contains(GRANTED_LOG_EXCERPT),
        "brief must contain the latest failure excerpt: {}",
        revision.description
    );
    assert!(
        revision.description.contains("attempt 1 did not fix CI"),
        "brief must list previous attempt outcomes: {}",
        revision.description
    );
    assert!(
        revision.description.contains("human-granted extra"),
        "brief must mark this as a human-granted extra attempt: {}",
        revision.description
    );

    let (status, reason) = chore_state(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert!(reason.is_none(), "grant must unblock the exhausted parent");
}

#[tokio::test]
async fn grant_ci_fix_attempt_refuses_when_ci_fix_revision_is_live() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4300";
    let (product, chore) = make_in_review(&db, "C-grant-live", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("first grant");
    let err = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect_err("second grant while live");
    assert!(
        err.to_string().contains("already queued or running"),
        "refusal must name the live revision: {err:#}"
    );
    assert_eq!(db.count_granted_ci_attempts(&chore).unwrap(), 1);
}

#[tokio::test]
async fn grant_ci_fix_attempt_refuses_when_not_exhausted() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4301";
    let (product, chore) = make_in_review(&db, "C-grant-budget", pr);
    db.insert_ci_remediation(crate::work::CiRemediationInsertInput {
        product_id: product,
        work_item_id: chore.clone(),
        pr_url: pr.into(),
        pr_number: 4301,
        head_branch: "feature".into(),
        head_sha_at_trigger: "head-1".into(),
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: GRANTED_FAILED_CHECKS.into(),
        failure_kind: "pr_branch_ci".into(),
        before_commit_sha: None,
    })
    .unwrap()
    .expect("insert");
    db.increment_ci_attempts_used(&chore).unwrap();
    let pub_ = Arc::new(RecordingPublisher::default());
    let err = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect_err("grant before exhaustion");
    assert!(
        err.to_string().contains("not exhausted"),
        "refusal must name the budget: {err:#}"
    );
}

#[tokio::test]
async fn grant_ci_fix_attempt_refuses_when_pr_is_closed() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4302";
    let (product, chore) = make_in_review(&db, "C-grant-closed", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let checker = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::ClosedUnmerged);
    let err = grant_ci_fix_attempt(&db, pub_.as_ref(), &checker, &chore)
        .await
        .expect_err("grant on closed PR");
    assert!(
        err.to_string().contains("closed"),
        "refusal must name the closed PR: {err:#}"
    );
}

const CURRENT_HEAD_B: &str = "head-B-current";
const HEAD_B_PANIC: &str = "thread 'linux_host' panicked at unique-b-panic-marker";
const HEAD_B_FAILED_CHECKS: &str = r#"[{"name":"linux-host-test","conclusion":"FAILURE","target_url":"https://buildkite.com/foo/bar/builds/99#job-b","provider":"buildkite","provider_job_id":"job-b"}]"#;

fn head_b_log_reader(
    _provider: crate::ci_log_reader::CiProvider,
    _target_url: &str,
) -> Box<dyn crate::ci_log_reader::CiLogReader> {
    Box::new(crate::ci_log_reader::FixedContentLogReader::new(HEAD_B_PANIC))
}

#[tokio::test]
async fn grant_ci_fix_attempt_targets_current_head_not_last_recorded_attempt() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4342";
    let (product, chore) = make_in_review(&db, "C-grant-current-head", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'fail', ci_required_detail = ?3 WHERE id = ?1",
            rusqlite::params![
                &chore,
                CURRENT_HEAD_B,
                r#"[{"name":"linux-host-test","conclusion":"FAILURE"}]"#
            ],
        )
        .unwrap();
    crate::ci_watch::failing_checks_hooks::set_commit_failures(Some(vec![crate::RequiredCheckFailure {
        job_key: None,
        name: "linux-host-test".into(),
        conclusion: "FAILURE".into(),
        target_url: "https://buildkite.com/foo/bar/builds/99#job-b".into(),
        provider: crate::CiProvider::Buildkite,
        provider_job_id: Some("job-b".into()),
    }]));
    crate::ci_watch::ci_log_reader_hooks::set_factory(Some(head_b_log_reader));
    let pub_ = Arc::new(RecordingPublisher::default());

    let granted = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("grant on current head");
    crate::ci_watch::failing_checks_hooks::reset();
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert_eq!(
        granted.attempt.head_sha_at_trigger, CURRENT_HEAD_B,
        "granted attempt must target the PR's current head, not the last recorded attempt"
    );
    assert!(
        granted.attempt.failed_checks.contains("linux-host-test"),
        "granted attempt must carry the current failing check: {}",
        granted.attempt.failed_checks
    );
    let revision = match db.get_work_item(&granted.revision_task_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert!(
        revision.description.contains(HEAD_B_PANIC),
        "brief must contain the current head's failure excerpt: {}",
        revision.description
    );
    assert!(
        !revision.description.contains(GRANTED_LOG_EXCERPT),
        "brief must not reuse the previous attempt's excerpt: {}",
        revision.description
    );
    let tree = db.get_work_tree(&product).unwrap();
    let parent = tree
        .chores
        .iter()
        .find(|item| item.id == chore)
        .expect("parent chore on work tree");
    assert!(
        parent.has_in_progress_ci_fix_revision,
        "grant targeting the current head must count as an in-progress CI-fix revision"
    );
}

#[tokio::test]
async fn grant_ci_fix_attempt_on_same_head_keeps_the_copied_excerpt() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4343";
    let (product, chore) = make_in_review(&db, "C-grant-same-head", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    crate::ci_watch::ci_log_reader_hooks::set_factory(Some(head_b_log_reader));
    let pub_ = Arc::new(RecordingPublisher::default());

    let granted = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore).await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    let granted = granted.expect("grant on the recorded head");

    assert_eq!(granted.attempt.log_excerpt.as_deref(), Some(GRANTED_LOG_EXCERPT));
}

struct HangTailLogReader;

#[async_trait::async_trait]
impl crate::ci_log_reader::CiLogReader for HangTailLogReader {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        std::future::pending::<()>().await;
        unreachable!()
    }
    async fn read_log_full(&self, _: &str) -> anyhow::Result<String> {
        std::future::pending::<()>().await;
        unreachable!()
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

fn hang_tail_factory(_: crate::ci_log_reader::CiProvider, _: &str) -> Box<dyn crate::ci_log_reader::CiLogReader> {
    Box::new(HangTailLogReader)
}

#[tokio::test]
async fn grant_ci_fix_attempt_refuses_second_grant_while_first_is_gathering() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4343";
    let (product, chore) = make_in_review(&db, "C-grant-atomic", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'fail', ci_required_detail = ?3 WHERE id = ?1",
            rusqlite::params![&chore, CURRENT_HEAD_B, HEAD_B_FAILED_CHECKS],
        )
        .unwrap();
    crate::ci_watch::ci_log_reader_hooks::set_factory(Some(hang_tail_factory));
    let pub_ = Arc::new(RecordingPublisher::default());
    let grant1 = tokio::spawn({
        let db = db.clone();
        let pub_ = Arc::clone(&pub_);
        let chore = chore.clone();
        async move { grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore).await }
    });
    let mut inserted = false;
    for _ in 0..10_000 {
        tokio::task::yield_now().await;
        let rows = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
        if rows.len() >= 4 {
            inserted = true;
            break;
        }
    }
    assert!(
        inserted,
        "first grant must insert a pending row before hanging on log fetch"
    );
    let err = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect_err("second grant while the first is gathering");
    assert!(
        err.to_string().contains("already queued or running"),
        "concurrent grant must refuse: {err:#}"
    );
    grant1.abort();
    let _ = grant1.await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    let recovered = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("grant after the interrupted gather is abandoned");
    assert!(
        recovered.attempt.revision_task_id.is_some(),
        "recovery must stamp a revision on the new grant"
    );
}

const REQUIRED_NAME_ONLY: &str = r#"[{"name":"buildkite/mono/bazel-build-test","conclusion":"FAILURE"}]"#;
const OPTIONAL_GHA_FAILURE: &str = "optional-gha-lint";
const REQUIRED_BK_FAILURE: &str = "buildkite/mono/bazel-build-test";

fn optional_and_required_fetched() -> Vec<crate::RequiredCheckFailure> {
    vec![
        crate::RequiredCheckFailure {
            job_key: None,
            name: OPTIONAL_GHA_FAILURE.into(),
            conclusion: "FAILURE".into(),
            target_url: "https://github.com/spinyfin/mono/actions/runs/1/job/optional".into(),
            provider: crate::CiProvider::GithubActions,
            provider_job_id: Some("optional".into()),
        },
        crate::RequiredCheckFailure {
            job_key: None,
            name: REQUIRED_BK_FAILURE.into(),
            conclusion: "FAILURE".into(),
            target_url: "https://buildkite.com/foo/bar/builds/42#job-required".into(),
            provider: crate::CiProvider::Buildkite,
            provider_job_id: Some("job-required".into()),
        },
    ]
}

#[tokio::test]
async fn grant_ci_fix_attempt_enriches_required_failures_without_optional_checks() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4344";
    let (product, chore) = make_in_review(&db, "C-grant-required-only", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'fail', ci_required_detail = ?3 WHERE id = ?1",
            rusqlite::params![&chore, CURRENT_HEAD_B, REQUIRED_NAME_ONLY],
        )
        .unwrap();
    crate::ci_watch::failing_checks_hooks::set_commit_failures(Some(optional_and_required_fetched()));
    crate::ci_watch::ci_log_reader_hooks::set_factory(Some(head_b_log_reader));
    let pub_ = Arc::new(RecordingPublisher::default());

    let granted = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("grant");
    crate::ci_watch::failing_checks_hooks::reset();
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        granted.attempt.failed_checks.contains(REQUIRED_BK_FAILURE),
        "required check must stay selected: {}",
        granted.attempt.failed_checks
    );
    assert!(
        granted.attempt.failed_checks.contains("job-required"),
        "fetched identity must enrich the required check: {}",
        granted.attempt.failed_checks
    );
    assert!(
        !granted.attempt.failed_checks.contains(OPTIONAL_GHA_FAILURE),
        "optional failing checks must not replace the required set: {}",
        granted.attempt.failed_checks
    );
}

#[tokio::test]
async fn grant_ci_fix_attempt_falls_back_to_ledger_identity_when_fetch_is_empty() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4345";
    let (product, chore) = make_in_review(&db, "C-grant-ledger-fallback", pr);
    seed_exhausted_ci(&db, &product, &chore, pr);
    let last_head = "head-3";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'fail', ci_required_detail = ?3 WHERE id = ?1",
            rusqlite::params![&chore, last_head, REQUIRED_NAME_ONLY],
        )
        .unwrap();
    crate::ci_watch::failing_checks_hooks::set_commit_failures(Some(Vec::new()));
    let pub_ = Arc::new(RecordingPublisher::default());

    let granted = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("grant");
    crate::ci_watch::failing_checks_hooks::reset();

    assert!(
        granted.attempt.failed_checks.contains("job"),
        "same-head fallback must restore ledger job identity: {}",
        granted.attempt.failed_checks
    );
    assert_eq!(
        granted.attempt.log_excerpt.as_deref(),
        Some(GRANTED_LOG_EXCERPT),
        "same-head fallback must keep the ledger excerpt"
    );
}

#[tokio::test]
async fn grant_ci_fix_attempt_works_with_zero_automatic_budget_and_no_prior_row() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4346";
    let (_product, chore) = make_in_review(&db, "C-grant-zero-budget", pr);
    db.set_ci_attempt_budget(&chore, Some(0)).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'fail', ci_required_detail = ?3 WHERE id = ?1",
            rusqlite::params![&chore, CURRENT_HEAD_B, REQUIRED_NAME_ONLY],
        )
        .unwrap();
    db.mark_chore_blocked_ci_failure_exhausted(&chore, pr)
        .unwrap()
        .expect("flip to exhausted");
    crate::ci_watch::failing_checks_hooks::set_commit_failures(Some(optional_and_required_fetched()));
    crate::ci_watch::ci_log_reader_hooks::set_factory(Some(head_b_log_reader));
    let pub_ = Arc::new(RecordingPublisher::default());

    let granted = grant_ci_fix_attempt(&db, pub_.as_ref(), &fix_checker(), &chore)
        .await
        .expect("grant with zero automatic budget");
    crate::ci_watch::failing_checks_hooks::reset();
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
    assert_eq!(db.count_granted_ci_attempts(&chore).unwrap(), 1);
    let snap = db.ci_budget_snapshot(&chore).unwrap().expect("snapshot");
    assert_eq!(snap.effective, 0);
    assert_eq!(snap.per_pr_override, Some(0));
    assert!(granted.attempt.revision_task_id.is_some());
}
