use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::{CiRepairBandaid, CiRepairPush};

const PR: &str = "https://github.com/org/repo/pull/1";

struct Row {
    opened_at: String,
    first_driver: Option<String>,
    baseline_head: Option<String>,
    first_ci: Option<String>,
    merged_at: Option<String>,
}

fn ledger(db: &WorkDb, root: &str) -> Option<Row> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT opened_at, first_driver, baseline_head, first_ci, merged_at
             FROM pr_family_outcomes WHERE work_item_id = ?1",
            [root],
            |row| {
                Ok(Row {
                    opened_at: row.get(0)?,
                    first_driver: row.get(1)?,
                    baseline_head: row.get(2)?,
                    first_ci: row.get(3)?,
                    merged_at: row.get(4)?,
                })
            },
        )
        .optional()
        .unwrap()
}

fn first_head(db: &WorkDb, root: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT first_head FROM pr_family_outcomes WHERE work_item_id = ?1",
            [root],
            |row| row.get(0),
        )
        .unwrap()
}

fn ledger_rows(db: &WorkDb) -> i64 {
    db.connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM pr_family_outcomes", [], |row| row.get(0))
        .unwrap()
}

fn sql(db: &WorkDb, statement: &str, params: impl rusqlite::Params) {
    db.connect().unwrap().execute(statement, params).unwrap();
}

fn launch(db: &WorkDb, execution: &WorkExecution, driver: &str, arms: Option<&str>) {
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&execution.id)
            .driver(driver)
            .model("model")
            .maybe_experiment_arms(arms)
            .build(),
    )
    .unwrap();
}

fn make_revision(db: &WorkDb, product: &str, root: &str, name: &str) -> Task {
    let revision = create_test_chore(db, product, format!("{name} of {root}"));
    sql(
        db,
        "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
        params![revision.id, root],
    );
    revision
}

fn publish_pr(db: &WorkDb, root: &str) {
    sql(db, "UPDATE tasks SET pr_url=?2 WHERE id=?1", params![root, PR]);
}

fn set_times(db: &WorkDb, execution: &str, start: i64) {
    sql(
        db,
        "UPDATE work_executions SET created_at=?2, started_at=?2 WHERE id=?1",
        params![execution, start.to_string()],
    );
}

/// A run of `execution` created at `at`, with `tokens` input tokens (or none).
fn add_run(db: &WorkDb, execution: &WorkExecution, at: i64, tokens: Option<i64>) {
    let run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    sql(
        db,
        "UPDATE work_runs SET model='model', input_tokens=?2, output_tokens=?3, created_at=?4 WHERE id=?1",
        params![run.id, tokens, tokens.map(|_| 0), at.to_string()],
    );
}

fn merge(db: &WorkDb, root: &str, at: i64) {
    sql(
        db,
        "UPDATE pr_family_outcomes SET merged_at=?2 WHERE work_item_id=?1",
        params![root, at.to_string()],
    );
}

#[test]
fn the_first_launch_of_a_family_opens_its_row() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    sql(&db, "UPDATE tasks SET pr_head_sha='published' WHERE id=?1", [&root.id]);
    let execution = create_ready_chore_execution(&db, &root.id);
    assert!(
        ledger(&db, &root.id).is_none(),
        "nothing opens before a launch is recorded"
    );

    launch(&db, &execution, "claude", None);

    let row = ledger(&db, &root.id).expect("the first launch opens the family");
    assert_eq!(row.first_driver.as_deref(), Some("claude"));
    assert_eq!(row.baseline_head.as_deref(), Some("published"));
    assert!(
        row.opened_at.parse::<i64>().is_ok(),
        "opened_at is epoch seconds: {}",
        row.opened_at
    );
    assert_eq!((row.first_ci, row.merged_at), (None, None));
    assert_eq!(first_head(&db, &root.id), None);
}

#[test]
fn a_family_opens_without_any_experiment_running() {
    // The ledger is not an experiment's: an empty or unrecorded arm set opens it too.
    for arms in [None, Some("{}"), Some(r#"{"alpha":"treatment"}"#)] {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let root = create_test_chore(&db, &product, "root");
        let execution = create_ready_chore_execution(&db, &root.id);
        launch(&db, &execution, "codex", arms);
        assert_eq!(ledger_rows(&db), 1, "{arms:?}");
    }
}

#[test]
fn later_launches_in_the_family_do_not_reopen_or_change_the_row() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let first = create_ready_chore_execution(&db, &root.id);
    launch(&db, &first, "claude", None);
    let before = ledger(&db, &root.id).unwrap();
    sql(&db, "UPDATE tasks SET pr_head_sha='later' WHERE id=?1", [&root.id]);

    let revision = make_revision(&db, &product, &root.id, "revision");
    let second = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &second, "codex", None);
    // A retry of the first execution launches again too.
    launch(&db, &first, "grok", None);

    assert_eq!(ledger_rows(&db), 1);
    let after = ledger(&db, &root.id).unwrap();
    assert_eq!(after.first_driver.as_deref(), Some("claude"));
    assert_eq!(after.baseline_head, before.baseline_head);
    assert_eq!(after.opened_at, before.opened_at);
    assert!(
        ledger(&db, &revision.id).is_none(),
        "a revision is never its own family"
    );
}

#[test]
fn a_revision_launching_first_opens_the_family_of_its_root() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let revision = make_revision(&db, &product, &root.id, "revision");
    let execution = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &execution, "claude", None);
    assert!(ledger(&db, &root.id).is_some());
    assert!(ledger(&db, &revision.id).is_none());
}

#[test]
fn a_family_that_launched_before_the_ledger_is_never_opened_mid_life() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let first = create_ready_chore_execution(&db, &root.id);
    launch(&db, &first, "claude", None);
    // The family launched before the ledger existed: it has a launched
    // execution and no row.
    sql(&db, "DELETE FROM pr_family_outcomes", []);

    let revision = make_revision(&db, &product, &root.id, "revision");
    let second = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &second, "claude", None);

    assert_eq!(
        ledger_rows(&db),
        0,
        "a later launch must not pass for the family's first"
    );
}

#[test]
fn a_family_whose_only_pre_ledger_launch_was_a_guide_is_never_opened_mid_life() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    publish_pr(&db, &root.id);
    let (_series, comparison) = crate::test_support::seed_review_guide_series(&db, &root.id);
    let guide = db
        .create_pr_review_guide_execution(&comparison, "https://github.com/acme/widget")
        .unwrap();
    launch(&db, &guide, "claude", None);
    // The family launched (via a review guide) before the ledger existed.
    sql(&db, "DELETE FROM pr_family_outcomes", []);
    assert_eq!(ledger_rows(&db), 0, "no launched task execution, and no ledger row");

    let later = create_ready_chore_execution(&db, &root.id);
    launch(&db, &later, "codex", None);

    assert_eq!(
        ledger_rows(&db),
        0,
        "a later launch must not pass for the family's first"
    );
}

#[test]
fn an_unlaunched_execution_does_not_count_as_an_earlier_launch() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    // Created, never launched: a pre-start failure leaves rows like this.
    let _never_launched = create_ready_chore_execution(&db, &root.id);
    let launched = create_ready_chore_execution(&db, &root.id);
    launch(&db, &launched, "claude", None);
    assert!(ledger(&db, &root.id).is_some());
}

#[test]
fn a_work_item_that_is_not_a_task_opens_nothing() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "stand-in");
    let execution = create_ready_chore_execution(&db, &task.id);
    sql(
        &db,
        "UPDATE work_executions SET work_item_id='not-a-task' WHERE id=?1",
        [&execution.id],
    );
    launch(&db, &execution, "claude", None);
    assert_eq!(ledger_rows(&db), 0);
}

#[test]
fn first_ci_is_the_first_terminal_result_on_the_first_head_after_the_first_launch() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    sql(&db, "UPDATE tasks SET pr_head_sha='before' WHERE id=?1", [&root.id]);
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);

    let observe = |head: &str, state: &str| {
        {
            let conn = db.connect().unwrap();
            observe_ci(&conn, &root.id, Some(head), state).unwrap();
        }
        ledger(&db, &root.id).unwrap().first_ci
    };
    // The head that existed at the first launch never counts.
    assert_eq!(observe("before", "success"), None);
    assert_eq!(observe("first", "in_progress"), None);
    assert_eq!(observe("first", "fail").as_deref(), Some("fail"));
    // A rerun on the same head, or a fix on a new head, cannot rewrite it.
    assert_eq!(observe("first", "success").as_deref(), Some("fail"));
    assert_eq!(observe("fix", "success").as_deref(), Some("fail"));
    assert_eq!(first_head(&db, &root.id).as_deref(), Some("first"));
}

/// Drive one family through: worker publishes a head that fails CI, then (while
/// still live) pushes a passing head. `observer` is how first CI reaches the
/// ledger for the failing head: the worker's own `pr checks --wait`, or the
/// merge poller, which in the treatment arm sees the delivered head.
fn first_ci_after_fix_pushed_while_worker_live(poller_sees_failing_head: bool) -> (Option<String>, Option<String>) {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    sql(&db, "UPDATE tasks SET pr_head_sha='before' WHERE id=?1", [&root.id]);
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);

    db.record_pr_head_published(&root.id, "bad").unwrap();
    if poller_sees_failing_head {
        let conn = db.connect().unwrap();
        observe_ci(&conn, &root.id, Some("bad"), "fail").unwrap();
    } else {
        db.record_family_ci_observation(&root.id, "bad", "fail").unwrap();
    }
    db.record_pr_head_published(&root.id, "fixed").unwrap();
    db.record_family_ci_observation(&root.id, "fixed", "success").unwrap();
    {
        let conn = db.connect().unwrap();
        observe_ci(&conn, &root.id, Some("fixed"), "success").unwrap();
    }
    (ledger(&db, &root.id).unwrap().first_ci, first_head(&db, &root.id))
}

#[test]
fn first_ci_records_the_failed_first_head_whichever_path_observes_it() {
    // Control: the live worker's wait observes the failing head, then it pushes a fix.
    let control = first_ci_after_fix_pushed_while_worker_live(false);
    // Treatment: the poller observes the delivered failing head.
    let treatment = first_ci_after_fix_pushed_while_worker_live(true);
    assert_eq!(control, (Some("fail".to_owned()), Some("bad".to_owned())));
    assert_eq!(treatment, control);
}

#[test]
fn a_fix_pushed_before_any_observation_cannot_replace_the_first_head() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);
    db.record_pr_head_published(&root.id, "bad").unwrap();
    db.record_pr_head_published(&root.id, "fixed").unwrap();
    // Only the fixed head's green result is ever observed: first CI stays unobserved.
    db.record_family_ci_observation(&root.id, "fixed", "success").unwrap();
    assert_eq!(first_head(&db, &root.id).as_deref(), Some("bad"));
    assert_eq!(ledger(&db, &root.id).unwrap().first_ci, None);
}

#[test]
fn ci_is_observed_through_a_revision_and_ignored_for_unknown_families() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let revision = make_revision(&db, &product, &root.id, "revision");
    let stranger = create_test_chore(&db, &product, "never launched");
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);
    {
        let conn = db.connect().unwrap();
        observe_ci(&conn, &revision.id, Some("head"), "success").unwrap();
        observe_ci(&conn, &stranger.id, Some("head"), "fail").unwrap();
        observe_ci(&conn, &root.id, None, "fail").unwrap();
    }
    assert_eq!(ledger(&db, &root.id).unwrap().first_ci.as_deref(), Some("success"));
    assert_eq!(ledger_rows(&db), 1, "a family that never launched records nothing");
}

#[test]
fn the_merge_is_stamped_once_through_any_family_member() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let revision = make_revision(&db, &product, &root.id, "revision");
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);
    {
        let conn = db.connect().unwrap();
        record_merge(&conn, &revision.id, "100").unwrap();
        record_merge(&conn, &root.id, "200").unwrap();
        record_merge(&conn, "not-a-task", "300").unwrap();
    }
    assert_eq!(ledger(&db, &root.id).unwrap().merged_at.as_deref(), Some("100"));
}

#[test]
fn the_merge_poller_and_the_poll_state_write_the_ledger() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);
    sql(
        &db,
        "UPDATE tasks SET pr_url=?2, status='in_review' WHERE id=?1",
        params![root.id, PR],
    );
    db.update_task_pr_poll_state(
        &root.id,
        PrPollStateInput {
            pr_head_sha: Some("first"),
            ci_required_state: "success",
            ..Default::default()
        },
    )
    .unwrap();
    db.mark_chore_pr_merged(&root.id, PR).unwrap();
    let row = ledger(&db, &root.id).unwrap();
    assert_eq!(row.first_ci.as_deref(), Some("success"));
    assert!(row.merged_at.is_some());
}

const ALPHA_TREATED: &str = r#"{"alpha":"treatment"}"#;
const ALPHA_CONTROL: &str = r#"{"alpha":"control"}"#;

/// A family with a published PR whose first execution launched with `arms`.
fn family(db: &WorkDb, product: &str, name: &str, arms: Option<&str>) -> (Task, WorkExecution) {
    let root = create_test_chore(db, product, name);
    publish_pr(db, &root.id);
    let execution = create_ready_chore_execution(db, &root.id);
    launch(db, &execution, "claude", arms);
    (root, execution)
}

#[test]
fn without_an_experiment_every_family_with_a_pr_is_read_with_no_arms() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (open, _) = family(&db, &product, "open", None);
    let (merged, _) = family(&db, &product, "merged", Some(ALPHA_TREATED));
    merge(&db, &merged.id, 50);
    // No PR yet: not a PR family.
    let unpublished = create_test_chore(&db, &product, "no pr");
    launch(&db, &create_ready_chore_execution(&db, &unpublished.id), "claude", None);
    // Tombstoned: not read.
    let (deleted, _) = family(&db, &product, "deleted", None);
    sql(&db, "UPDATE tasks SET deleted_at='9' WHERE id=?1", [&deleted.id]);

    let records = db.family_outcome_records(None, None, None).unwrap();
    let roots: Vec<_> = records.iter().map(|record| record.family_root.as_str()).collect();
    assert_eq!(roots.len(), 2, "{roots:?}");
    assert!(roots.contains(&open.id.as_str()) && roots.contains(&merged.id.as_str()));
    assert!(records.iter().all(|record| record.launch_arms.is_empty()));
    let merged_record = records.iter().find(|record| record.family_root == merged.id).unwrap();
    assert!(merged_record.merged);
    assert!(merged_record.opened_at_epoch_s.is_some());
    assert_eq!(merged_record.merged_at_epoch_s, Some(50));
    assert_eq!(merged_record.first_driver.as_deref(), Some("claude"));
    assert_eq!(merged_record.product_id.as_deref(), Some(product.as_str()));
    let product_name = db.get_product(&product).unwrap().unwrap().name;
    assert_eq!(merged_record.product_name.as_deref(), Some(product_name.as_str()));
    let open_record = records.iter().find(|record| record.family_root == open.id).unwrap();
    assert!(!open_record.merged);
    assert_eq!(open_record.merged_at_epoch_s, None);
    // Experiment comparisons reuse the observed merge already in the ledger,
    // even when there is no separate terminal PR observation.
    let experiment_records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let merged_record = experiment_records
        .iter()
        .find(|record| record.family_root == merged.id)
        .unwrap();
    assert_eq!(merged_record.pr_outcome.as_deref(), Some("merged"));
}

#[test]
fn an_experiment_reads_every_family_with_classified_launch_arms_including_not_enrolled_and_not_recorded() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (treated, _) = family(&db, &product, "treated", Some(ALPHA_TREATED));
    let (other, _) = family(&db, &product, "other experiment", Some(r#"{"beta":"control"}"#));
    let (unrecorded, _) = family(&db, &product, "unrecorded", None);
    let (bare, _) = family(&db, &product, "bare", Some("{}"));
    // A family whose revision launched under the other arm, and one whose
    // revision recorded nothing for the experiment.
    let (flipped, _) = family(&db, &product, "flipped", Some(ALPHA_TREATED));
    let revision = make_revision(&db, &product, &flipped.id, "revision");
    launch(
        &db,
        &create_ready_chore_execution(&db, &revision.id),
        "claude",
        Some(ALPHA_CONTROL),
    );
    let (half_recorded, _) = family(&db, &product, "half recorded", Some(ALPHA_CONTROL));
    let revision = make_revision(&db, &product, &half_recorded.id, "revision");
    launch(
        &db,
        &create_ready_chore_execution(&db, &revision.id),
        "claude",
        Some("{}"),
    );
    // Created but never launched: its arms are not in the record.
    let never = create_ready_chore_execution(&db, &treated.id);
    sql(
        &db,
        "UPDATE work_executions SET experiment_arms=?2 WHERE id=?1",
        params![never.id, ALPHA_CONTROL],
    );

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let arms = |root: &Task| {
        let mut arms = records
            .iter()
            .find(|record| record.family_root == root.id)
            .unwrap_or_else(|| panic!("{} is read", root.name))
            .launch_arms
            .clone();
        arms.sort();
        arms
    };
    assert_eq!(
        records.len(),
        6,
        "every family in window returns for arm/exclusion counting"
    );
    assert_eq!(arms(&treated), [RecordedLaunchArm::Arm("treatment".to_owned())]);
    assert_eq!(
        arms(&flipped),
        [
            RecordedLaunchArm::Arm("control".to_owned()),
            RecordedLaunchArm::Arm("treatment".to_owned()),
        ]
    );
    assert_eq!(
        arms(&half_recorded),
        [
            RecordedLaunchArm::Arm("control".to_owned()),
            RecordedLaunchArm::NotEnrolled,
        ]
    );
    assert_eq!(arms(&other), [RecordedLaunchArm::NotEnrolled]);
    assert_eq!(arms(&bare), [RecordedLaunchArm::NotEnrolled]);
    assert_eq!(arms(&unrecorded), [RecordedLaunchArm::NotRecorded]);
}

#[test]
fn a_family_is_read_through_its_revisions_and_its_review_guide() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, _) = family(&db, &product, "root", Some(ALPHA_TREATED));
    // A review guide's work item is a source comparison hanging off the root.
    let (_series, comparison) = crate::test_support::seed_review_guide_series(&db, &root.id);
    let guide = db
        .create_pr_review_guide_execution(&comparison, "https://github.com/acme/widget")
        .unwrap();
    launch(&db, &guide, "claude", Some(ALPHA_CONTROL));

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    assert_eq!(records.len(), 1);
    let mut arms = records[0].launch_arms.clone();
    arms.sort();
    assert_eq!(
        arms,
        [
            RecordedLaunchArm::Arm("control".to_owned()),
            RecordedLaunchArm::Arm("treatment".to_owned()),
        ]
    );
}

#[test]
fn guide_ownership_survives_source_pruning_without_duplicate_runs() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "root", Some(ALPHA_TREATED));
    set_times(&db, &first.id, 10);
    let (_series, comparison) = crate::test_support::seed_review_guide_series(&db, &root.id);
    let guide = db
        .create_pr_review_guide_execution(&comparison, "https://github.com/acme/widget")
        .unwrap();
    launch(&db, &guide, "claude", Some(ALPHA_CONTROL));
    set_times(&db, &guide.id, 20);
    add_run(&db, &guide, 25, Some(100));
    merge(&db, &root.id, 50);

    for pruned in [false, true] {
        if pruned {
            sql(
                &db,
                "DELETE FROM pr_review_guide_source_comparisons WHERE id=?1",
                [&comparison],
            );
        }
        let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.launch_arms.len(), 2);
        assert!(
            record
                .launch_arms
                .contains(&RecordedLaunchArm::Arm("control".to_owned()))
        );
        assert_eq!(record.runs.len(), 1);
        let run = &record.runs[0];
        assert_eq!(run.work_item_id, root.id);
        assert_eq!(run.work_item_name.as_deref(), Some(root.name.as_str()));
        assert_eq!(run.input_tokens, Some(100));
    }
}

#[test]
fn a_post_merge_launch_does_not_move_a_merged_family_into_mixed() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "root", Some(ALPHA_TREATED));
    set_times(&db, &first.id, 10);
    merge(&db, &root.id, 50);

    let after = make_revision(&db, &product, &root.id, "after the merge");
    let late = create_ready_chore_execution(&db, &after.id);
    launch(&db, &late, "claude", Some("{}"));
    set_times(&db, &late.id, 90);

    let (_series, comparison) = crate::test_support::seed_review_guide_series(&db, &root.id);
    let guide = db
        .create_pr_review_guide_execution(&comparison, "https://github.com/acme/widget")
        .unwrap();
    launch(&db, &guide, "claude", Some("{}"));
    set_times(&db, &guide.id, 91);

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].launch_arms,
        [RecordedLaunchArm::Arm("treatment".to_owned())],
        "post-merge empty-arm launches must not mix a merged family"
    );
}

#[test]
fn outcome_facts_are_counted_per_family_up_to_the_merge() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "root", Some(ALPHA_TREATED));
    set_times(&db, &first.id, 10);
    add_run(&db, &first, 11, Some(100));
    // Two launched revisions before the merge, one after, one never launched.
    for at in [20, 30] {
        let revision = make_revision(&db, &product, &root.id, &format!("before the merge {at}"));
        let execution = create_ready_chore_execution(&db, &revision.id);
        launch(&db, &execution, "claude", Some(ALPHA_TREATED));
        set_times(&db, &execution.id, at);
        add_run(&db, &execution, at + 1, Some(10));
    }
    let after_merge = make_revision(&db, &product, &root.id, "after the merge");
    let late = create_ready_chore_execution(&db, &after_merge.id);
    launch(&db, &late, "claude", Some(ALPHA_TREATED));
    set_times(&db, &late.id, 90);
    add_run(&db, &late, 91, Some(1000));
    let _unlaunched = make_revision(&db, &product, &root.id, "never launched");
    merge(&db, &root.id, 50);

    // Review facts: accepted verdicts before the merge count, a stale one and a
    // late one do not; two pre-merge batches and one post-merge batch with one
    // live and one tombstoned follow-up.
    let live = create_test_chore(&db, &product, "post-merge follow-up");
    let tombstoned = create_test_chore(&db, &product, "orphaned follow-up");
    let conn = db.connect().unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at)
         VALUES ('b1','{root}','b','{{}}','1','pre_merge',1,'{PR}','completed','t1','1'),
                ('b2','{root}','b','{{}}','2','pre_merge',1,'{PR}','failed','t2','2'),
                ('b3','{root}','b','{{}}','60','post_merge',1,'{PR}','completed','t3','60'),
                ('b4','{root}','b','{{}}','61','post_merge',1,'{PR}','completed','t4','61');",
        root = root.id
    ))
    .unwrap();
    for (id, findings, outcome, at) in [
        ("accepted", 3, crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, 40),
        ("stale", 4, crate::REVIEW_GATE_OUTCOME_STALE_HEAD, 41),
        ("late", 5, crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, 70),
    ] {
        conn.execute(
            "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, gate_outcome, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, first.id, root.id, findings, outcome, at.to_string()],
        )
        .unwrap();
    }
    conn.execute("UPDATE tasks SET deleted_at='99' WHERE id=?1", [&tombstoned.id])
        .unwrap();
    for (id, batch, followup) in [("v-live", "b3", &live.id), ("v-dead", "b4", &tombstoned.id)] {
        conn.execute(
            "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, gate_outcome, created_at, batch_id, revision_task_id)
             VALUES (?1, ?2, ?3, 1, ?4, '61', ?5, ?6)",
            params![id, first.id, root.id, crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, batch, followup],
        )
        .unwrap();
    }
    drop(conn);
    // The first head's CI failed.
    observe_ci(&db.connect().unwrap(), &root.id, Some("h1"), "fail").unwrap();

    let records = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert!(record.merged);
    assert_eq!(record.first_ci, Some(false));
    assert_eq!(record.revisions, 2, "two launched revisions before the merge");
    assert_eq!(record.ci_fix_loops, 0, "ordinary revisions are not CI-fix loops");
    assert_eq!(record.review_batches, 2, "pre-merge batches, whatever their status");
    assert_eq!(
        record.accepted_reviews, 1,
        "only informative verdicts before merge count"
    );
    assert_eq!(
        record.findings, 3,
        "the accepted verdict before the merge; stale and later verdicts are not counted"
    );
    assert_eq!(record.followups, 1, "the tombstoned follow-up is not counted");
    let mut tokens: Vec<_> = record.runs.iter().map(|run| run.input_tokens).collect();
    tokens.sort();
    assert_eq!(
        tokens,
        [Some(10), Some(10), Some(100)],
        "the run after the merge is not the family's cost"
    );
}

#[test]
fn only_merged_families_carry_runs() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (open, execution) = family(&db, &product, "open", None);
    add_run(&db, &execution, 5, Some(10));
    let (merged, execution) = family(&db, &product, "merged", None);
    add_run(&db, &execution, 5, Some(10));
    merge(&db, &merged.id, 50);
    let records = db.family_outcome_records(None, None, None).unwrap();
    let runs = |root: &Task| {
        records
            .iter()
            .find(|record| record.family_root == root.id)
            .unwrap()
            .runs
            .len()
    };
    assert_eq!(runs(&open), 0);
    assert_eq!(runs(&merged), 1);
}

#[test]
fn a_family_with_a_run_with_no_measurement_is_read_as_such() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (merged, execution) = family(&db, &product, "merged", None);
    add_run(&db, &execution, 5, None);
    merge(&db, &merged.id, 50);
    let records = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(records[0].runs.len(), 1);
    assert_eq!(records[0].runs[0].input_tokens, None);
}

#[test]
fn an_empty_ledger_reads_as_no_families() {
    let (_dir, db) = open_db();
    assert!(db.family_outcome_records(None, None, None).unwrap().is_empty());
    assert!(db.family_outcome_records(Some("alpha"), None, None).unwrap().is_empty());
}

#[test]
fn ci_fix_loops_count_launched_ci_fix_revisions_and_ci_remediation_executions_up_to_merge() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "root", Some(ALPHA_TREATED));
    set_times(&db, &first.id, 10);

    // One ordinary revision (not a CI-fix loop).
    let ordinary = make_revision(&db, &product, &root.id, "ordinary revision");
    let ordinary_exec = create_ready_chore_execution(&db, &ordinary.id);
    launch(&db, &ordinary_exec, "claude", Some(ALPHA_TREATED));
    set_times(&db, &ordinary_exec.id, 15);

    // Two launched CI-fix revisions before merge.
    for (idx, at) in [(1, 20), (2, 25)] {
        let rev = make_revision(&db, &product, &root.id, &format!("ci fix {idx}"));
        sql(
            &db,
            "UPDATE tasks SET created_via = ?2 WHERE id = ?1",
            params![rev.id, format!("{CREATED_VIA_CI_FIX_PREFIX}cir_{idx}")],
        );
        let exec = create_ready_chore_execution(&db, &rev.id);
        launch(&db, &exec, "claude", Some(ALPHA_TREATED));
        set_times(&db, &exec.id, at);
    }

    // One unlaunched CI-fix revision (must not count).
    let unlaunched = make_revision(&db, &product, &root.id, "unlaunched ci fix");
    sql(
        &db,
        "UPDATE tasks SET created_via = 'ci-fix:cir_unlaunched' WHERE id = ?1",
        [&unlaunched.id],
    );
    let _never = create_ready_chore_execution(&db, &unlaunched.id);

    // One launched `ci_remediation` retrigger execution before merge (counts).
    let retrigger = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(root.id.clone())
                .kind(boss_protocol::ExecutionKind::CiRemediation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    launch(&db, &retrigger, "claude", Some(ALPHA_TREATED));
    set_times(&db, &retrigger.id, 30);

    // One CI-fix revision launched after merge (must not count).
    let late_rev = make_revision(&db, &product, &root.id, "late ci fix");
    sql(
        &db,
        "UPDATE tasks SET created_via = 'ci-fix:cir_late' WHERE id = ?1",
        [&late_rev.id],
    );
    let late_exec = create_ready_chore_execution(&db, &late_rev.id);
    launch(&db, &late_exec, "claude", Some(ALPHA_TREATED));
    set_times(&db, &late_exec.id, 90);

    merge(&db, &root.id, 50);

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].revisions, 3,
        "ordinary + 2 launched CI-fix revisions before merge"
    );
    assert_eq!(
        records[0].ci_fix_loops, 3,
        "2 launched CI-fix revisions + 1 launched ci_remediation execution before merge"
    );
}

#[test]
fn ci_fix_run_metrics_and_next_ci_green_are_read_up_to_merge() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "root", Some(ALPHA_TREATED));
    set_times(&db, &first.id, 10);

    let rev = make_revision(&db, &product, &root.id, "ci fix tokens");
    sql(
        &db,
        "UPDATE tasks SET created_via = ?2 WHERE id = ?1",
        params![rev.id, format!("{CREATED_VIA_CI_FIX_PREFIX}cir_tokens")],
    );
    let exec = create_ready_chore_execution(&db, &rev.id);
    launch(&db, &exec, "claude", Some(ALPHA_TREATED));
    set_times(&db, &exec.id, 20);
    add_run(&db, &exec, 21, Some(100));
    sql(
        &db,
        "UPDATE work_runs SET agent_active_ms = 5000 WHERE execution_id = ?1",
        [&exec.id],
    );

    let attempt = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&product)
                .work_item_id(&root.id)
                .pr_url(PR)
                .pr_number(1)
                .head_branch("feature")
                .head_sha_at_trigger("sha-green")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("remediation row");
    sql(
        &db,
        "UPDATE ci_remediations SET status = 'succeeded', created_at = '30' WHERE id = ?1",
        [&attempt.id],
    );
    let failed = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&product)
                .work_item_id(&root.id)
                .pr_url(PR)
                .pr_number(1)
                .head_branch("feature")
                .head_sha_at_trigger("sha-red")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("failed remediation row");
    sql(
        &db,
        "UPDATE ci_remediations SET status = 'failed', created_at = '35' WHERE id = ?1",
        [&failed.id],
    );
    let late = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&product)
                .work_item_id(&root.id)
                .pr_url(PR)
                .pr_number(1)
                .head_branch("feature")
                .head_sha_at_trigger("sha-late")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("late remediation row");
    sql(
        &db,
        "UPDATE ci_remediations SET status = 'succeeded', created_at = '90' WHERE id = ?1",
        [&late.id],
    );

    for (attempt, head, result, bandaid) in [
        (&attempt, "repair-green", "success", CiRepairBandaid::Detected),
        (&failed, "repair-red", "fail", CiRepairBandaid::NotDetected),
    ] {
        db.record_ci_repair_push(
            CiRepairPush::builder()
                .attempt_id(&attempt.id)
                .work_item_id(&root.id)
                .attempt_kind("fix")
                .original_head(&attempt.head_sha_at_trigger)
                .repair_head(head)
                .bandaid(bandaid)
                .build(),
        )
        .unwrap();
        crate::ci_repair_outcomes::observe_ci(&db.connect().unwrap(), &root.id, Some(head), "in_flight").unwrap();
        crate::ci_repair_outcomes::observe_ci(&db.connect().unwrap(), &root.id, Some(head), result).unwrap();
        sql(
            &db,
            "UPDATE ci_repair_outcomes SET elapsed_ms = 17000 WHERE attempt_id = ?1",
            [&attempt.id],
        );
    }
    merge(&db, &root.id, 50);

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].ci_fix_run_tokens, vec![100]);
    assert_eq!(records[0].ci_fix_run_wall_ms, vec![17000, 17000]);
    assert_eq!(records[0].ci_fix_bandaid_detected, 1);
    assert_eq!(records[0].ci_fix_bandaid_measured, 2);
    assert_eq!(records[0].ci_fix_succeeded, 1, "only the observed repair head counts");
    assert_eq!(records[0].ci_fix_attempts, 2, "two pushed fixes with terminal CI");
}

#[test]
fn ci_fix_tokens_normalise_codex_cache_reads_once() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, _) = family(&db, &product, "mixed drivers", Some(ALPHA_TREATED));
    for driver in ["codex", "claude"] {
        let rev = make_revision(&db, &product, &root.id, driver);
        sql(
            &db,
            "UPDATE tasks SET created_via = ?2 WHERE id = ?1",
            params![rev.id, format!("{CREATED_VIA_CI_FIX_PREFIX}{driver}")],
        );
        let exec = create_ready_chore_execution(&db, &rev.id);
        launch(&db, &exec, driver, Some(ALPHA_TREATED));
        add_run(&db, &exec, 21, Some(100000));
        sql(
            &db,
            "UPDATE work_runs SET input_tokens = 100000, output_tokens = 5000,
            cache_creation_tokens = 0, cache_read_tokens = 80000 WHERE execution_id = ?1",
            [&exec.id],
        );
    }
    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let mut tokens = records[0].ci_fix_run_tokens.clone();
    tokens.sort();
    assert_eq!(tokens, vec![105000, 185000]);
}

#[test]
fn treated_fallbacks_are_counted_from_launched_revision_attempts() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, _) = family(&db, &product, "fallback root", Some(ALPHA_TREATED));
    let rev = make_revision(&db, &product, &root.id, "fallback revision");
    let exec = create_ready_chore_execution(&db, &rev.id);
    launch(&db, &exec, "claude", Some(r#"{"ci_fix_detailed_brief":"treatment"}"#));
    let attempt = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&product)
                .work_item_id(&root.id)
                .pr_url(PR)
                .pr_number(1)
                .head_branch("feature")
                .head_sha_at_trigger("failing-head")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &rev.id).unwrap();
    let records = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(records[0].ci_fix_fallbacks, 1);
    assert!(
        db.set_ci_remediation_failure_detail(&attempt.id, r#"{"ok":true}"#)
            .unwrap()
            .is_none(),
        "a later fetch cannot replace a launch-used snapshot"
    );
    let records = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(
        records[0].ci_fix_fallbacks, 1,
        "the original fallback stays in reporting"
    );
}

#[test]
fn window_bounds_filter_families_by_half_open_opened_at() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (early, _) = family(&db, &product, "early", Some(ALPHA_TREATED));
    let (at_since, _) = family(&db, &product, "at_since", Some(ALPHA_TREATED));
    let (middle, _) = family(&db, &product, "middle", Some(ALPHA_CONTROL));
    let (at_until, _) = family(&db, &product, "at_until", Some(ALPHA_CONTROL));
    for (task, opened_at) in [(&early, 99), (&at_since, 100), (&middle, 150), (&at_until, 200)] {
        sql(
            &db,
            "UPDATE pr_family_outcomes SET opened_at = ?2 WHERE work_item_id = ?1",
            params![task.id, opened_at.to_string()],
        );
    }

    let roots = |since, until| -> Vec<String> {
        db.family_outcome_records(Some("alpha"), since, until)
            .unwrap()
            .into_iter()
            .map(|r| r.family_root)
            .collect()
    };

    assert_eq!(
        roots(Some(100), Some(200)),
        vec![at_since.id.clone(), middle.id.clone()],
        "half-open [since, until) includes opened_at == since and excludes opened_at == until"
    );
    assert_eq!(
        roots(Some(150), None),
        vec![middle.id.clone(), at_until.id.clone()],
        "since-only has no upper bound"
    );
    assert_eq!(
        roots(None, Some(150)),
        vec![early.id, at_since.id],
        "until-only has no lower bound"
    );
    assert_eq!(roots(None, None).len(), 4, "omitting both bounds reads all-time");
}

fn first_green_at(db: &WorkDb, root: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT first_green_at FROM pr_family_outcomes WHERE work_item_id = ?1",
            [root],
            |row| row.get(0),
        )
        .unwrap()
}

/// A launched family whose root is in review with a published PR: the shape a
/// family has once its worker run has ended.
fn ready_family(db: &WorkDb, baseline: &str) -> (Task, Task) {
    let product = create_product(db);
    let root = create_test_chore(db, &product, "root");
    sql(
        db,
        "UPDATE tasks SET pr_head_sha=?2, pr_url=?3 WHERE id=?1",
        params![root.id, baseline, PR],
    );
    let execution = create_ready_chore_execution(db, &root.id);
    launch(db, &execution, "claude", None);
    sql(db, "UPDATE tasks SET status='in_review' WHERE id=?1", [&root.id]);
    let revision = make_revision(db, &product, &root.id, "revision");
    sql(db, "UPDATE tasks SET status='done' WHERE id=?1", [&revision.id]);
    (root, revision)
}

fn observe(db: &WorkDb, item: &str, head: Option<&str>, state: &str, mergeable: &str, now: &str) {
    let conn = db.connect().unwrap();
    observe_green(&conn, item, head, state, mergeable, now).unwrap();
}

#[test]
fn first_green_is_the_first_ready_success_on_any_head_the_family_published() {
    let (_dir, db) = open_db();
    let (root, _) = ready_family(&db, "before");
    let seen = |head: Option<&str>, state: &str, now: &str| {
        observe(&db, &root.id, head, state, "mergeable", now);
        first_green_at(&db, &root.id)
    };
    // The head that existed at the first launch, a missing head and a non-green result never count.
    assert_eq!(seen(Some("before"), "success", "100"), None);
    assert_eq!(seen(None, "success", "100"), None);
    assert_eq!(seen(Some("first"), "fail", "110"), None);
    assert_eq!(seen(Some("first"), "in_progress", "120"), None);
    // A failed first head does not stop a later green head from counting: the worker fixed it.
    assert_eq!(seen(Some("fix"), "success", "130").as_deref(), Some("130"));
    // The stamp is the first ready moment and never moves.
    assert_eq!(seen(Some("fix2"), "success", "140").as_deref(), Some("130"));
}

#[test]
fn green_ci_is_not_ready_while_the_worker_is_running_or_a_revision_is_open() {
    let (_dir, db) = open_db();
    let (root, revision) = ready_family(&db, "before");
    let stamp = |now: &str| {
        observe(&db, &root.id, Some("head"), "success", "mergeable", now);
        first_green_at(&db, &root.id)
    };
    // The worker's run has not ended: the root is still active, so green CI is not readiness.
    sql(&db, "UPDATE tasks SET status='active' WHERE id=?1", [&root.id]);
    assert_eq!(stamp("10"), None);
    sql(&db, "UPDATE tasks SET status='in_review' WHERE id=?1", [&root.id]);
    // An open revision (running or blocked) can still change the PR.
    for status in ["todo", "active", "blocked"] {
        sql(
            &db,
            "UPDATE tasks SET status=?2 WHERE id=?1",
            params![revision.id, status],
        );
        assert_eq!(stamp("20"), None, "revision {status}");
    }
    sql(&db, "UPDATE tasks SET status='done' WHERE id=?1", [&revision.id]);
    // A blocked family or a PR that is not mergeable is not ready either.
    sql(&db, "UPDATE tasks SET blocked_reason='waiting' WHERE id=?1", [&root.id]);
    assert_eq!(stamp("30"), None);
    sql(&db, "UPDATE tasks SET blocked_reason=NULL WHERE id=?1", [&root.id]);
    observe(&db, &root.id, Some("head"), "success", "conflicting", "40");
    assert_eq!(first_green_at(&db, &root.id), None);
    // The first poll that sees every condition holding stamps it.
    assert_eq!(stamp("50").as_deref(), Some("50"));
}

#[test]
fn first_green_is_observed_through_a_revision_and_ignored_for_unknown_families() {
    let (_dir, db) = open_db();
    let (root, revision) = ready_family(&db, "before");
    let product = create_product(&db);
    let stranger = create_test_chore(&db, &product, "never launched");
    observe(&db, &stranger.id, Some("head"), "success", "mergeable", "50");
    observe(&db, &revision.id, Some("head"), "success", "mergeable", "60");
    assert_eq!(first_green_at(&db, &root.id).as_deref(), Some("60"));
    assert_eq!(ledger_rows(&db), 1, "a family that never launched records nothing");
}

#[test]
fn a_family_opened_before_first_green_existed_is_never_stamped() {
    let (_dir, db) = open_db();
    let (root, _) = ready_family(&db, "before");
    // The state of a row that predates the column: tracked flag at its migration default.
    sql(
        &db,
        "UPDATE pr_family_outcomes SET green_tracked=0 WHERE work_item_id=?1",
        [&root.id],
    );
    observe(&db, &root.id, Some("head"), "success", "mergeable", "70");
    assert_eq!(first_green_at(&db, &root.id), None);
}

#[test]
fn first_green_reaches_the_family_outcome_record() {
    let (_dir, db) = open_db();
    let (root, _) = ready_family(&db, "before");

    let records = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(records[0].first_green_at_epoch_s, None);

    observe(&db, &root.id, Some("head"), "success", "mergeable", "4242");
    let records = db.family_outcome_records(None, None, None).unwrap();
    assert_eq!(records[0].first_green_at_epoch_s, Some(4242));
}

#[test]
fn the_first_green_migration_is_idempotent_and_keeps_existing_rows() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(&db, &execution, "claude", None);
    let conn = db.connect().unwrap();
    migrate_first_green_at(&conn).unwrap();
    migrate_first_green_at(&conn).unwrap();
    assert!(table_has_column(&conn, "pr_family_outcomes", "first_green_at").unwrap());
    drop(conn);
    assert!(ledger(&db, &root.id).is_some());
}

#[test]
fn the_first_green_migration_leaves_a_pre_column_row_untracked() {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn).unwrap();
    conn.execute(
        "INSERT INTO pr_family_outcomes (work_item_id, opened_at, baseline_head) VALUES ('old', '1', 'h0')",
        [],
    )
    .unwrap();
    migrate_first_green_at(&conn).unwrap();
    let (green, tracked): (Option<String>, i64) = conn
        .query_row(
            "SELECT first_green_at, green_tracked FROM pr_family_outcomes WHERE work_item_id = 'old'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (green, tracked),
        (None, 0),
        "a family opened before the column is left unmeasured"
    );
}

#[test]
fn experiment_read_loads_open_family_runs_and_recorded_experiment_matches() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (open, open_exec) = family(&db, &product, "open", Some(ALPHA_CONTROL));
    let open_run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&open_exec.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    sql(
        &db,
        "UPDATE work_runs SET model='model', input_tokens=500, output_tokens=0, created_at='20' WHERE id=?1",
        [&open_run.id],
    );
    db.record_run_experiment_matches(&open_run.id, &["alpha".to_owned(), "alpha".to_owned()], Some(true))
        .unwrap();

    let (merged, merged_exec) = family(&db, &product, "merged", Some(ALPHA_TREATED));
    set_times(&db, &merged_exec.id, 10);
    let merged_run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&merged_exec.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    sql(
        &db,
        "UPDATE work_runs SET model='model', input_tokens=300, output_tokens=0, created_at='25' WHERE id=?1",
        [&merged_run.id],
    );
    db.record_run_experiment_matches(&merged_run.id, &[], Some(false))
        .unwrap();
    merge(&db, &merged.id, 50);

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let open_rec = records.iter().find(|r| r.family_root == open.id).unwrap();
    assert_eq!(open_rec.runs.len(), 1);
    assert_eq!(
        open_rec.run_investigation_routing_qualification.get(&open_run.id),
        Some(&true)
    );
    assert_eq!(
        open_rec.run_experiment_matches.get(&open_run.id),
        Some(&vec!["alpha".to_owned()])
    );
    let merged_rec = records.iter().find(|r| r.family_root == merged.id).unwrap();
    assert_eq!(merged_rec.runs.len(), 1);
    assert_eq!(
        merged_rec.run_investigation_routing_qualification.get(&merged_run.id),
        Some(&false)
    );
    assert_eq!(
        merged_rec.run_experiment_matches.get(&merged_run.id),
        Some(&Vec::<String>::new())
    );
    sql(
        &db,
        "UPDATE work_runs SET experiment_matches='[]' WHERE id=?1",
        [&merged_run.id],
    );
    let legacy = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let legacy = legacy.iter().find(|r| r.family_root == merged.id).unwrap();
    assert_eq!(legacy.run_experiment_matches.get(&merged_run.id), Some(&vec![]));
    assert!(
        !legacy
            .run_investigation_routing_qualification
            .contains_key(&merged_run.id)
    );
}

#[test]
fn experiment_reads_unpublished_and_deleted_families_with_original_arms() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (unpublished, _) = family(&db, &product, "unpublished", Some(ALPHA_TREATED));
    let (deleted, _) = family(&db, &product, "deleted", Some(r#"{"alpha":"control"}"#));
    sql(&db, "UPDATE tasks SET pr_url=NULL WHERE id=?1", [&unpublished.id]);
    sql(&db, "UPDATE tasks SET deleted_at='9' WHERE id=?1", [&deleted.id]);
    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    assert_eq!(records.len(), 2);
    for (root, reason, arm) in [
        (&unpublished.id, "no_pr", "treatment"),
        (&deleted.id, "deleted", "control"),
    ] {
        let record = records.iter().find(|r| &r.family_root == root).unwrap();
        assert_eq!(record.exclusion.as_deref(), Some(reason));
        assert_eq!(record.launch_arms, vec![RecordedLaunchArm::Arm(arm.into())]);
        assert!(record.runs.is_empty());
    }
    let roots = read_family_outcomes_for_roots(&db.connect().unwrap(), &[&unpublished.id, &deleted.id], false).unwrap();
    assert_eq!(roots.len(), 2);
    assert!(roots.iter().all(|r| r.exclusion.is_some()));
}

#[test]
fn retired_review_experiments_still_read_recorded_family_arms() {
    for key in ["delta_rereview", "codex_review_sol"] {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        for arm in ["control", "treatment"] {
            let encoded = serde_json::json!({key: arm}).to_string();
            let (root, _) = family(&db, &product, arm, Some(&encoded));
            let records = db.family_outcome_records(Some(key), None, None).unwrap();
            let record = records.iter().find(|record| record.family_root == root.id).unwrap();
            assert_eq!(record.launch_arms, [RecordedLaunchArm::Arm(arm.to_owned())]);
        }
        assert_eq!(db.family_outcome_records(Some(key), None, None).unwrap().len(), 2);
    }
}

#[test]
fn experiment_event_records_resolves_missing_launch_drivers_and_bounds_window() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let mut item = create_test_chore(&db, &product, "event-driver-fallback");
    item.driver = Some("codex".into());
    sql(&db, "UPDATE tasks SET driver='codex' WHERE id=?1", [&item.id]);
    let exec = create_ready_chore_execution(&db, &item.id);
    // Simulate a recorded arm set with a missing launch-tuple driver (legacy / pre-launch-tuple).
    sql(
        &db,
        "UPDATE work_executions SET experiment_arms=?1 WHERE id=?2",
        [ALPHA_TREATED, exec.id.as_str()],
    );
    let early = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&exec.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    let in_win = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&exec.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    sql(&db, "UPDATE work_runs SET created_at='50' WHERE id=?1", [&early.id]);
    sql(&db, "UPDATE work_runs SET created_at='150' WHERE id=?1", [&in_win.id]);
    db.record_run_experiment_matches(&in_win.id, &["alpha".to_owned()], Some(true))
        .unwrap();

    let windowed = db.experiment_event_records("alpha", Some(100), Some(200)).unwrap();
    assert_eq!(windowed.len(), 1);
    assert_eq!(windowed[0].run.run_id, in_win.id);
    assert_eq!(windowed[0].arm.as_deref(), Some("treatment"));
    assert_eq!(windowed[0].run.driver.as_deref(), Some("codex"));
    assert_eq!(windowed[0].experiment_matches, Some(vec!["alpha".to_owned()]));
    assert_eq!(windowed[0].investigation_routing, Some(true));
}

#[test]
fn experiment_family_enrolment_records_include_launches_outside_an_execution_window() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "mixed later", Some(ALPHA_CONTROL));
    set_times(&db, &first.id, 50);
    let revision = make_revision(&db, &product, &root.id, "later treatment");
    let later = create_ready_chore_execution(&db, &revision.id);
    launch(&db, &later, "claude", Some(ALPHA_TREATED));
    set_times(&db, &later.id, 100);
    let (in_window, _) = db
        .usage_duration_records_for_window(100, 101, true, None, None)
        .unwrap();
    assert_eq!(in_window.duration_executions.len(), 1);
    assert_eq!(in_window.duration_executions[0].execution_id, later.id);
    let enrolments = db
        .experiment_family_enrolment_records("alpha", &[root.id.as_str()])
        .unwrap();
    assert_eq!(enrolments.len(), 1);
    assert_eq!(enrolments[0].family_root, root.id);
    assert_eq!(
        enrolments[0].launch_arms,
        vec![
            RecordedLaunchArm::Arm("control".into()),
            RecordedLaunchArm::Arm("treatment".into()),
        ]
    );
}

#[test]
fn experiment_family_enrolment_records_omit_roots_without_a_ledger_row() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, _) = family(&db, &product, "tracked", Some(ALPHA_CONTROL));
    let enrolments = db
        .experiment_family_enrolment_records("alpha", &[root.id.as_str(), "noise-task-1"])
        .unwrap();
    assert_eq!(enrolments.len(), 1);
    assert_eq!(enrolments[0].family_root, root.id);
}

#[test]
fn duration_records_attach_a_review_guide_to_its_owner_family() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(&db, &product, "guide family", Some(ALPHA_TREATED));
    set_times(&db, &first.id, 100);
    let revision = make_revision(&db, &product, &root.id, "source series");
    let guide = create_ready_chore_execution(&db, &root.id);
    sql(
        &db,
        "UPDATE work_executions SET kind='pr_review_guide', work_item_id='comparison-gone', owner_task_id=?2, created_at='100', started_at='100' WHERE id=?1",
        [&guide.id, &revision.id],
    );
    let (records, _) = db
        .usage_duration_records_for_window(100, 101, false, None, None)
        .unwrap();
    let guide_row = records
        .duration_executions
        .iter()
        .find(|execution| execution.execution_id == guide.id)
        .expect("guide execution is in the window");
    assert_eq!(guide_row.experiment_family_root.as_deref(), Some(root.id.as_str()));
}

#[test]
fn experiment_comparison_records_matches_separate_reads() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
    drop(conn);

    for (since, until) in [
        (None, None),
        (Some(1700000000), None),
        (Some(1700000000), Some(1800000000)),
    ] {
        let separate_families = db
            .family_outcome_records(Some("claude_lean_environment_v2"), since, until)
            .unwrap();
        let separate_events = db
            .experiment_event_records("claude_lean_environment_v2", since, until)
            .unwrap();
        let (shared_families, shared_events) = db
            .experiment_comparison_records("claude_lean_environment_v2", since, until)
            .unwrap();
        assert_eq!(format!("{shared_families:?}"), format!("{separate_families:?}"));
        assert_eq!(format!("{shared_events:?}"), format!("{separate_events:?}"));
    }
}

#[test]
fn post_merge_review_findings_and_followup_dispositions_are_counted() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, first) = family(
        &db,
        &product,
        "root",
        Some(r#"{"post_merge_review_sonnet":"treatment"}"#),
    );
    set_times(&db, &first.id, 10);
    merge(&db, &root.id, 50);

    // Seed five post-merge follow-ups across every disposition state:
    // 1. merged PR (`done` + pr_url) -> confirmed
    // 2. human-accepted (`done`, no pr_url, no `no_changes_needed`) -> confirmed
    // 3. archived -> rejected
    // 4. closed `no_changes_needed` without a PR -> rejected
    // 5. still open (`in_review`) -> neither confirmed nor rejected
    let merged_fu = create_test_chore(&db, &product, "confirmed merged");
    let accepted_fu = create_test_chore(&db, &product, "confirmed accepted");
    let archived_fu = create_test_chore(&db, &product, "rejected archived");
    let noop_fu = create_test_chore(&db, &product, "rejected noop");
    let open_fu = create_test_chore(&db, &product, "still open");
    let noop_exec = create_ready_chore_execution(&db, &noop_fu.id);

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'done', pr_url = 'https://github.com/acme/widget/pull/999' WHERE id = ?1",
        [&merged_fu.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&accepted_fu.id])
        .unwrap();
    conn.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&archived_fu.id])
        .unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&noop_fu.id])
        .unwrap();
    conn.execute(
        "UPDATE work_executions SET run_done_outcome = 'no_changes_needed' WHERE id = ?1",
        [&noop_exec.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&open_fu.id])
        .unwrap();

    for (idx, (batch_id, verdict_id, findings_count, outcome, fu_id)) in [
        (
            "pm1",
            "v1",
            2,
            crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            Some(merged_fu.id.as_str()),
        ),
        (
            "pm2",
            "v2",
            1,
            crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            Some(accepted_fu.id.as_str()),
        ),
        (
            "pm3",
            "v3",
            3,
            crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            Some(archived_fu.id.as_str()),
        ),
        (
            "pm4",
            "v4",
            1,
            crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            Some(noop_fu.id.as_str()),
        ),
        (
            "pm5",
            "v5",
            2,
            crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            Some(open_fu.id.as_str()),
        ),
        ("pm6", "v6", 0, crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, None),
        // Non-informative verdict must not count toward post-merge reviews/findings.
        ("pm7", "v7", 9, crate::REVIEW_GATE_OUTCOME_GAVE_UP, None),
    ]
    .into_iter()
    .enumerate()
    {
        let ts = (60 + idx).to_string();
        conn.execute(
            "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at)
             VALUES (?1, ?2, 'b', '{}', ?3, 'post_merge', 1, ?4, 'completed', ?5, ?3)",
            params![batch_id, root.id, ts, PR, format!("sha_{idx}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, gate_outcome, created_at, batch_id, revision_task_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![verdict_id, first.id, root.id, findings_count, outcome, ts, batch_id, fu_id],
        )
        .unwrap();
    }
    drop(conn);

    let records = db
        .family_outcome_records(Some("post_merge_review_sonnet"), None, None)
        .unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.post_merge_reviews, 6);
    assert_eq!(record.post_merge_findings, 9);
    assert_eq!(record.followups, 5);
    assert_eq!(record.post_merge_followups_confirmed, 2);
    assert_eq!(record.post_merge_followups_rejected, 2);
}

#[test]
fn experiment_comparison_records_give_review_runs_their_round() {
    use boss_protocol::ReviewYieldPhase::PreMergeRound1;
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (root, implementation) = family(&db, &product, "root", Some(ALPHA_TREATED));
    let revision = make_revision(&db, &product, &root.id, "review fix");
    let execution = |work_item: &str, kind: &str| {
        let execution = create_ready_chore_execution(&db, work_item);
        sql(
            &db,
            "UPDATE work_executions SET kind=?2, status='completed' WHERE id=?1",
            params![execution.id, kind],
        );
        execution
    };
    let review = execution(&root.id, "pr_review");
    let fix = execution(&revision.id, "revision_implementation");
    let ci_fix = execution(&root.id, "ci_remediation");
    for run in [&implementation, &review, &fix, &ci_fix] {
        add_run(&db, run, 10, Some(1));
    }
    sql(
        &db,
        "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                        pr_number, pr_url, status, target_sha, updated_at)
         VALUES ('batch', ?1, 'base', '{}', '1', 'pre_merge', 1, ?2, 'completed', 'head', '1')",
        params![root.id, PR],
    );
    sql(
        &db,
        "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, revision_warranted,
                                         gate_outcome, revision_task_id, created_at, batch_id)
         VALUES ('verdict', ?1, ?2, 1, 1, 'completed_with_findings', ?3, '1', 'batch')",
        params![review.id, root.id, revision.id],
    );
    let rounds = || {
        let (records, _) = db.experiment_comparison_records("alpha", None, None).unwrap();
        [&review, &fix, &ci_fix].map(|execution| {
            records[0]
                .runs
                .iter()
                .find(|run| run.execution_id == execution.id)
                .expect("the run is in the family")
                .review_round
        })
    };

    assert_eq!(rounds(), [Some(PreMergeRound1), Some(PreMergeRound1), None]);

    // A follow-up the review minted is a family of its own, and its run still
    // takes the round of the batch that minted it.
    let followup = create_test_chore(&db, &product, "review follow-up");
    publish_pr(&db, &followup.id);
    let followup_run = execution(&followup.id, "chore_implementation");
    add_run(&db, &followup_run, 10, Some(1));
    launch(&db, &followup_run, "claude", Some(ALPHA_TREATED));
    sql(
        &db,
        "UPDATE pr_review_verdicts SET revision_task_id=?1 WHERE id='verdict'",
        params![followup.id],
    );
    let (records, _) = db.experiment_comparison_records("alpha", None, None).unwrap();
    let family = records
        .iter()
        .find(|record| record.family_root == followup.id)
        .expect("the follow-up is its own family");
    assert_eq!(family.runs[0].review_round, Some(PreMergeRound1));

    db.set_cost_review_attribution_enabled(false).unwrap();
    assert_eq!(rounds(), [None, None, None]);
}

#[test]
fn first_launch_is_the_earliest_arm_ever_recorded_for_the_key() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
    conn.execute_batch(
        "UPDATE work_executions SET experiment_arms = NULL;
         UPDATE work_executions SET experiment_arms = '{\"alpha\":\"treatment\"}'
          WHERE id IN (SELECT execution_id FROM work_runs ORDER BY CAST(created_at AS INTEGER) LIMIT 2);",
    )
    .unwrap();
    let earliest: Option<i64> = conn
        .query_row("SELECT MIN(CAST(created_at AS INTEGER)) FROM work_runs", [], |row| {
            row.get(0)
        })
        .unwrap();
    drop(conn);

    assert!(earliest.is_some());
    assert_eq!(db.experiment_first_launch_epoch_s("alpha").unwrap(), earliest);
    assert_eq!(db.experiment_first_launch_epoch_s("beta").unwrap(), None);
}

#[test]
fn first_launch_survives_the_arm_being_rewritten_to_stopped() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
    conn.execute_batch(
        "UPDATE work_executions SET experiment_arms = NULL;
         UPDATE work_executions SET experiment_arms = '{\"alpha\":\"stopped\"}'
          WHERE id IN (SELECT execution_id FROM work_runs ORDER BY CAST(created_at AS INTEGER) LIMIT 1);",
    )
    .unwrap();
    let earliest: Option<i64> = conn
        .query_row("SELECT MIN(CAST(created_at AS INTEGER)) FROM work_runs", [], |row| {
            row.get(0)
        })
        .unwrap();
    drop(conn);

    assert!(earliest.is_some());
    assert_eq!(db.experiment_first_launch_epoch_s("alpha").unwrap(), earliest);
}

#[test]
fn family_report_keeps_run_boundaries_and_uses_recorded_closed_disposition() {
    let (_dir, db) = open_db();
    let root = create_test_chore(&db, create_product(&db), "Widget import");
    let execution = create_ready_chore_execution(&db, &root.id);
    launch(
        &db,
        &execution,
        "codex",
        Some(r#"{"free_workers_during_ci_v1":"treatment"}"#),
    );
    publish_pr(&db, &root.id);
    add_run(&db, &execution, 100, Some(10));
    sql(
        &db,
        "UPDATE work_runs SET started_at='100', finished_at='220' WHERE execution_id=?1",
        [&execution.id],
    );
    let read = || {
        db.family_outcome_records(Some("free_workers_during_ci_v1"), None, None)
            .unwrap()
    };
    let records = read();
    assert_eq!(records[0].runs[0].started_at_epoch_s, Some(100));
    assert_eq!(records[0].runs[0].finished_at_epoch_s, Some(220));
    assert_ne!(records[0].pr_outcome.as_deref(), Some("closed_unmerged"));
    sql(
        &db,
        "UPDATE work_executions SET status='completed' WHERE id=?1",
        [&execution.id],
    );
    sql(&db, "UPDATE tasks SET status='in_review' WHERE id=?1", [&root.id]);
    db.mark_chore_pr_closed_unmerged(&root.id, PR).unwrap();
    // Completing a card is not evidence of how its PR ended. The poller
    // separately records the observed terminal disposition.
    assert_eq!(read()[0].pr_outcome.as_deref(), Some("unknown"));
    db.cancel_live_pr_review_guides_on_first_terminal_observation(
        &root.id,
        PR,
        crate::PrTerminalDisposition::ClosedUnmerged,
        "observed closed PR",
    )
    .unwrap();
    assert_eq!(read()[0].pr_outcome.as_deref(), Some("closed_unmerged"));
}
