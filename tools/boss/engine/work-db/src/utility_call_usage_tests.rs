//! The utility-call ledger through the public readouts: every persisted call
//! must reach the window, task, rows, series and experiment projections once.

use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use boss_engine_storage_values::RecordedLaunchArm;

const TREATED: &str = r#"{"alpha":"treatment"}"#;
const CONTROL: &str = r#"{"alpha":"control"}"#;

fn sql(db: &WorkDb, statement: &str, params: impl rusqlite::Params) {
    db.connect().unwrap().execute(statement, params).unwrap();
}

/// An Anthropic call reporting every token class: 100 input, 20 output, 1000
/// cache read and 300 cache write (200 on the 5 minute TTL, 100 on 1 hour).
fn call(call_id: &str, task: &str, at: i64) -> UtilityCallUsageInput {
    UtilityCallUsageInput::builder()
        .call_id(call_id)
        .utility_task(task)
        .provider("anthropic")
        .model("claude-haiku-5-5")
        .created_at_epoch_s(at)
        .input_tokens(100)
        .output_tokens(20)
        .cache_read_tokens(1_000)
        .cache_creation_tokens(300)
        .cache_creation_5m_tokens(200)
        .cache_creation_1h_tokens(100)
        .build()
}

const CALL_TOTAL: i64 = 100 + 20 + 1_000 + 300;

fn record(db: &WorkDb, input: &UtilityCallUsageInput) -> i64 {
    match db.record_utility_call_usage(input).unwrap() {
        UtilityCallRecorded::Inserted(id) => id,
        UtilityCallRecorded::Duplicate(id) => panic!("expected a new row, found duplicate {id}"),
    }
}

fn rows_report(db: &WorkDb, since: i64, until: i64) -> boss_protocol::TokenUsageRowsReport {
    let records = db.usage_records_for_window(since, until).unwrap();
    boss_usage_report::build_usage_rows_report(
        &boss_usage_report::UsageRowsQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(until)
            .generated_at_epoch_s(until)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(14 * 86_400)
            .build(),
        &records,
        None,
    )
}

fn series_report(db: &WorkDb, since: i64, until: i64) -> boss_protocol::TokenUsageSeriesReport {
    let records = db.usage_series_records_for_window(since, until).unwrap();
    boss_usage_report::build_usage_series_report(
        &boss_usage_report::UsageSeriesQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(until)
            .generated_at_epoch_s(until)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(14 * 86_400)
            .bucket(boss_protocol::UsageBucketWidth::Week)
            .build(),
        &records,
        None,
    )
}

fn series_totals(report: &boss_protocol::TokenUsageSeriesReport) -> (i64, i64) {
    let cells = report.buckets.iter().flat_map(|bucket| bucket.cells.iter());
    (
        cells.clone().map(|cell| cell.measurement.total_tokens).sum(),
        cells.map(|cell| cell.tasks_completed_cost.total_tokens).sum(),
    )
}

#[test]
fn a_call_with_no_task_or_execution_reaches_window_rows_and_series_once() {
    let (_dir, db) = open_db();
    record(&db, &call("msg_1", "planner", 1_500));

    let window = db.cost_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(window.len(), 1);
    let record = &window[0];
    assert_eq!(record.execution_kind, "utility:planner");
    assert_eq!(record.work_item_id, "utility:planner");
    assert_eq!(record.pipeline_stage.as_deref(), Some("utility_call"));
    assert_eq!(record.driver.as_deref(), Some("claude"));
    assert_eq!(record.model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(
        (
            record.input_tokens,
            record.output_tokens,
            record.cache_read_tokens,
            record.cache_creation_tokens,
            record.cache_creation_5m_tokens,
            record.cache_creation_1h_tokens,
        ),
        (Some(100), Some(20), Some(1_000), Some(300), Some(200), Some(100))
    );
    assert!(db.cost_records_for_window(0, 1_000).unwrap().is_empty());
    assert!(db.cost_records_for_window(2_000, 3_000).unwrap().is_empty());

    let rows = rows_report(&db, 1_000, 2_000);
    // Anthropic input is net: the four classes add, with cache counted once.
    assert_eq!(rows.overall.total_tokens, CALL_TOTAL);
    assert_eq!(rows.overall.runs_total, 1);
    assert!(rows.tasks.is_empty());
    assert_eq!(rows.taskless.len(), 1);

    assert_eq!(series_totals(&series_report(&db, 1_000, 2_000)).0, CALL_TOTAL);
}

#[test]
fn an_owned_call_joins_its_task_and_revision_totals() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Owned work");
    let revision = create_test_chore(&db, &product, "Its revision");
    sql(
        &db,
        "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
        params![revision.id, task.id],
    );
    record(
        &db,
        &UtilityCallUsageInput::builder()
            .call_id("msg_a")
            .utility_task("review_guide")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(1_500)
            .input_tokens(10)
            .output_tokens(5)
            .owner_task_id(&task.id)
            .build(),
    );
    record(
        &db,
        &UtilityCallUsageInput::builder()
            .call_id("msg_b")
            .utility_task("live_status")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(1_600)
            .input_tokens(7)
            .output_tokens(3)
            .owner_task_id(&revision.id)
            .build(),
    );

    let (records, _) = db.cost_records_for_work_item_with_revisions(&task.id).unwrap();
    let mut owned: Vec<(&str, &str, Option<&str>)> = records
        .iter()
        .map(|r| {
            (
                r.execution_kind.as_str(),
                r.work_item_id.as_str(),
                r.work_item_name.as_deref(),
            )
        })
        .collect();
    owned.sort_unstable();
    assert_eq!(
        owned,
        [
            ("utility:live_status", revision.id.as_str(), Some("Its revision")),
            ("utility:review_guide", task.id.as_str(), Some("Owned work")),
        ]
    );
    assert_eq!(db.cost_records_for_work_item(&revision.id).unwrap().len(), 1);

    let rows = rows_report(&db, 1_000, 2_000);
    assert_eq!(rows.overall.total_tokens, 25);
    assert!(
        !rows.tasks.is_empty(),
        "the owned calls count under their tasks, not as taskless spend"
    );
    assert!(rows.taskless.is_empty());
}

#[test]
fn spend_before_the_window_still_counts_toward_a_task_completed_in_it() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Completed in window");
    sql(
        &db,
        "UPDATE tasks SET completed_at='1500', created_at='100' WHERE id=?1",
        [&task.id],
    );
    record(
        &db,
        &UtilityCallUsageInput::builder()
            .call_id("early")
            .utility_task("review_guide")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(400)
            .input_tokens(50)
            .output_tokens(1)
            .owner_task_id(&task.id)
            .build(),
    );
    let report = series_report(&db, 1_000, 2_000);
    assert_eq!(
        series_totals(&report),
        (0, 51),
        "the early call is outside the window's own spend but inside the completed task's cost"
    );
}

#[test]
fn repeating_a_response_is_idempotent_and_retries_stay_distinct() {
    let (_dir, db) = open_db();
    let first = record(&db, &call("msg_same", "planner", 1_500));
    assert_eq!(
        db.record_utility_call_usage(&call("msg_same", "planner", 1_500))
            .unwrap(),
        UtilityCallRecorded::Duplicate(first)
    );
    // A replay that reports different numbers does not rewrite the stored row.
    let mut altered = call("msg_same", "planner", 1_500);
    altered.input_tokens = Some(999_999);
    assert_eq!(
        db.record_utility_call_usage(&altered).unwrap(),
        UtilityCallRecorded::Duplicate(first)
    );
    record(&db, &call("msg_retry", "planner", 1_501));

    let window = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(window.len(), 2);
    assert_eq!(rows_report(&db, 0, i64::MAX).overall.total_tokens, 2 * CALL_TOTAL);
}

#[test]
fn missing_usage_is_null_with_a_reason_never_a_zero_and_reported_zero_stays_zero() {
    let (_dir, db) = open_db();
    let unknown = UtilityCallUsageInput::builder()
        .call_id("msg_unknown")
        .utility_task("planner")
        .provider("anthropic")
        .model("claude-haiku-5-5")
        .created_at_epoch_s(1_500)
        .build();
    let named = UtilityCallUsageInput::builder()
        .call_id("msg_named")
        .utility_task("planner")
        .provider("anthropic")
        .model("claude-haiku-5-5")
        .created_at_epoch_s(1_501)
        .usage_unavailable("stream_cut")
        .build();
    let zero = UtilityCallUsageInput::builder()
        .call_id("msg_zero")
        .utility_task("planner")
        .provider("anthropic")
        .model("claude-haiku-5-5")
        .created_at_epoch_s(1_502)
        .input_tokens(0)
        .output_tokens(0)
        .build();
    for input in [&unknown, &named, &zero] {
        record(&db, input);
    }
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    let by_reason: Vec<(Option<i64>, Option<i64>, Option<&str>)> = records
        .iter()
        .map(|r| (r.input_tokens, r.cache_read_tokens, r.usage_unavailable.as_deref()))
        .collect();
    assert_eq!(
        by_reason,
        [
            (None, None, Some(USAGE_MISSING_REASON)),
            (None, None, Some("stream_cut")),
            (Some(0), None, None),
        ]
    );
    let rows = rows_report(&db, 0, i64::MAX);
    assert_eq!(rows.overall.total_tokens, 0);
}

#[test]
fn recording_rejects_malformed_calls() {
    let (_dir, db) = open_db();
    let mut negative = call("msg_neg", "planner", 1);
    negative.output_tokens = Some(-1);
    let mut bad_arms = call("msg_arms", "planner", 1);
    bad_arms.experiment_arms = Some(r#"{"alpha":"maybe"}"#.into());
    let mut blank = call("  ", "planner", 1);
    blank.call_id = " ".into();
    for input in [negative, bad_arms, blank] {
        assert!(db.record_utility_call_usage(&input).is_err());
    }
    assert!(db.cost_records_for_window(0, i64::MAX).unwrap().is_empty());
}

#[test]
fn usage_survives_deletion_of_the_source_execution_run_and_task() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Retained spend");
    let execution = create_ready_chore_execution(&db, &task.id);
    record(
        &db,
        &UtilityCallUsageInput::builder()
            .call_id("msg_kept")
            .utility_task("review_guide")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(1_500)
            .input_tokens(40)
            .output_tokens(2)
            .owner_task_id(&task.id)
            .source_execution_id(&execution.id)
            .build(),
    );
    let before = db.cost_records_for_window(0, i64::MAX).unwrap();
    sql(&db, "DELETE FROM work_runs", []);
    sql(&db, "DELETE FROM work_executions", []);
    let after = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(after, before);
    assert_eq!(db.cost_records_for_work_item(&task.id).unwrap(), before);
    assert_eq!(rows_report(&db, 0, i64::MAX).overall.total_tokens, 42);
    let stored: Option<String> = db
        .connect()
        .unwrap()
        .query_row("SELECT source_execution_id FROM utility_call_usage", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored.as_deref(), Some(execution.id.as_str()));
}

/// A family with a published PR whose first execution launched under `arms`.
fn family(db: &WorkDb, product: &str, name: &str, arms: &str) -> boss_protocol::Task {
    let root = create_test_chore(db, product, name);
    sql(
        db,
        "UPDATE tasks SET pr_url='https://github.com/org/repo/pull/1' WHERE id=?1",
        [&root.id],
    );
    let execution = create_ready_chore_execution(db, &root.id);
    db.record_execution_launch(
        &crate::ExecutionLaunchRecord::builder()
            .execution_id(&execution.id)
            .driver("claude")
            .model("model")
            .experiment_arms(arms)
            .build(),
    )
    .unwrap();
    root
}

fn owned_armed_call(call_id: &str, root: &str, at: i64, arms: &str) -> UtilityCallUsageInput {
    UtilityCallUsageInput::builder()
        .call_id(call_id)
        .utility_task("review_guide")
        .provider("anthropic")
        .model("claude-haiku-5-5")
        .created_at_epoch_s(at)
        .input_tokens(100)
        .output_tokens(10)
        .owner_task_id(root)
        .experiment_arms(arms)
        .build()
}

#[test]
fn both_experiment_arms_and_their_families_carry_utility_spend_up_to_merge() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let treated = family(&db, &product, "treated", TREATED);
    let control = family(&db, &product, "control", CONTROL);
    record(&db, &owned_armed_call("t1", &treated.id, 100, TREATED));
    record(&db, &owned_armed_call("t2", &treated.id, 200, TREATED));
    record(&db, &owned_armed_call("c1", &control.id, 100, CONTROL));
    // After merge: not part of the family's measured spend.
    sql(
        &db,
        "UPDATE pr_family_outcomes SET merged_at='4000000000' WHERE work_item_id=?1",
        [&treated.id],
    );
    record(&db, &owned_armed_call("t_late", &treated.id, 4_100_000_000, TREATED));

    let (families, events) = db.experiment_comparison_records("alpha", None, None).unwrap();
    let stage_tokens = |root: &str| -> Vec<(Option<&str>, Option<i64>)> {
        families
            .iter()
            .find(|f| f.family_root == root)
            .unwrap()
            .runs
            .iter()
            .filter(|run| run.execution_kind.starts_with("utility:"))
            .map(|run| (run.pipeline_stage.as_deref(), run.input_tokens))
            .collect()
    };
    assert_eq!(
        stage_tokens(&treated.id),
        [(Some("review_guide"), Some(100)), (Some("review_guide"), Some(100))],
        "review-guide utility calls stay in the review_guide stage; the post-merge call is excluded"
    );
    assert_eq!(stage_tokens(&control.id), [(Some("review_guide"), Some(100))]);

    let arm_calls = |arm: &str| {
        events
            .iter()
            .filter(|e| e.run.execution_kind.starts_with("utility:") && e.arm.as_deref() == Some(arm))
            .count()
    };
    assert_eq!(arm_calls("treatment"), 3, "every armed call is an event, merged or not");
    assert_eq!(arm_calls("control"), 1);

    let windowed = db.experiment_event_records("alpha", Some(150), Some(250)).unwrap();
    let windowed: Vec<_> = windowed
        .iter()
        .filter(|e| e.run.execution_kind.starts_with("utility:"))
        .collect();
    assert_eq!(windowed.len(), 1);
    assert_eq!(windowed[0].arm.as_deref(), Some("treatment"));

    let records = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let treated_record = records.iter().find(|f| f.family_root == treated.id).unwrap();
    assert_eq!(
        treated_record.launch_arms,
        [RecordedLaunchArm::Arm("treatment".to_owned())]
    );
    let unarmed = db.family_outcome_records(None, None, None).unwrap();
    let merged = unarmed.iter().find(|f| f.family_root == treated.id).unwrap();
    assert_eq!(
        merged
            .runs
            .iter()
            .filter(|r| r.execution_kind.starts_with("utility:"))
            .count(),
        2,
        "the merged-family read stops at merge"
    );
    let open = unarmed.iter().find(|f| f.family_root == control.id).unwrap();
    assert!(
        open.runs.is_empty(),
        "open families carry no runs without an experiment"
    );
}

#[test]
fn a_call_owned_by_a_revision_is_attributed_to_the_chain_root_family() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = family(&db, &product, "root", TREATED);
    let revision = create_test_chore(&db, &product, "revision");
    sql(
        &db,
        "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
        params![revision.id, root.id],
    );
    record(
        &db,
        &UtilityCallUsageInput::builder()
            .call_id("rev_call")
            .utility_task("review_guide")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(100)
            .input_tokens(5)
            .owner_task_id(&revision.id)
            .build(),
    );
    let family_root: String = db
        .connect()
        .unwrap()
        .query_row("SELECT family_root_id FROM utility_call_usage", [], |row| row.get(0))
        .unwrap();
    assert_eq!(family_root, root.id);
    let (families, _) = db.experiment_comparison_records("alpha", None, None).unwrap();
    let runs = &families.iter().find(|f| f.family_root == root.id).unwrap().runs;
    assert_eq!(
        runs.iter().filter(|r| r.execution_kind.starts_with("utility:")).count(),
        1
    );
}

#[test]
fn the_migration_upgrades_an_older_database_and_is_idempotent() {
    let (dir, db) = open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        assert!(crate::table_exists(&conn, "utility_call_usage").unwrap());
        conn.execute_batch(&format!(
            "DROP TABLE utility_call_usage; DELETE FROM schema_migrations WHERE id = '{MIGRATION_ID}';"
        ))
        .unwrap();
    }
    drop(db);
    for _ in 0..2 {
        let upgraded = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(crate::table_exists(&conn, "utility_call_usage").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
    }
    drop(dir);
}

#[test]
fn window_and_owner_reads_seek_indexes() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let plan = |sql: String| -> String {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n")
    };
    let window = plan(format!(
        "{COST_SELECT_COLUMNS} {COST_FROM} WHERE u.created_at >= 1 AND u.created_at < 2"
    ));
    assert!(
        window.contains("idx_utility_call_usage_created_at"),
        "plan was:\n{window}"
    );
    let owner = plan(format!(
        "{COST_SELECT_COLUMNS} {COST_FROM} WHERE u.owner_task_id IN (SELECT value FROM json_each('[\"t\"]'))"
    ));
    assert!(owner.contains("idx_utility_call_usage_owner"), "plan was:\n{owner}");
}
