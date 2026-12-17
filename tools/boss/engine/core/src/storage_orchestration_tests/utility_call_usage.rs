//! Persisted utility-call spend through the public cost builders: window,
//! top, task (with revisions) and the experiment family readout each count a
//! call exactly once, with nothing from a work run or execution behind it.

use super::raw;
use crate::cost_report::outcomes::build_experiment_outcomes;
use crate::cost_report::{build_task_cost_report, build_top_cost_report, build_window_cost_report};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::utility_call_usage::UtilityCallUsageInput;
use crate::work::{ExecutionLaunchRecord, WorkDb};
use boss_protocol::ReviewYieldPhase;
use rusqlite::params;

const PR: &str = "https://github.com/org/repo/pull/1";
const TREATED: &str = r#"{"alpha":"treatment"}"#;
const CONTROL: &str = r#"{"alpha":"control"}"#;

/// 100 input, 20 output, 1000 cache read, 300 cache write.
const CALL_TOTAL: i64 = 1_420;

fn call(call_id: &str, slug: &str, owner: Option<&str>, arms: Option<&str>) -> UtilityCallUsageInput {
    UtilityCallUsageInput::builder()
        .call_id(call_id)
        .utility_task(slug)
        .provider("anthropic")
        .model("claude-haiku-5-5")
        .created_at_epoch_s(1_500)
        .input_tokens(100)
        .output_tokens(20)
        .cache_read_tokens(1_000)
        .cache_creation_tokens(300)
        .maybe_owner_task_id(owner)
        .maybe_experiment_arms(arms)
        .build()
}

fn record(db: &WorkDb, input: &UtilityCallUsageInput) {
    db.record_utility_call_usage(input).unwrap();
}

#[test]
fn unattributed_and_owned_calls_count_once_in_window_top_and_task_reports() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Owner");
    let revision = create_test_chore(&db, &product, "Revision");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision', parent_task_id=?2 WHERE id=?1",
            params![revision.id, task.id],
        )
        .unwrap();
    record(&db, &call("loose", "planner", None, None));
    record(&db, &call("own", "review_guide", Some(&task.id), None));
    record(&db, &call("rev", "live_status", Some(&revision.id), None));
    // A repeated response never doubles.
    record(&db, &call("own", "review_guide", Some(&task.id), None));

    let records = db.cost_records_for_window(1_000, 2_000).unwrap();
    let window = build_window_cost_report(1_000, 2_000, &records, true, 2_000);
    assert_eq!(window.overall.total_tokens, 3 * CALL_TOTAL);
    assert_eq!(window.overall.cache_read_tokens, Some(3_000));
    assert_eq!(window.overall.cache_creation_tokens, Some(900));
    let kinds: Vec<&str> = window.by_kind.iter().map(|b| b.label.as_str()).collect();
    for kind in ["utility:planner", "utility:review_guide", "utility:live_status"] {
        assert!(kinds.contains(&kind), "{kind} missing from {kinds:?}");
    }

    let top = build_top_cost_report(1_000, 2_000, 10, &records, true, 2_000);
    assert_eq!(top.rows.len(), 3);
    assert!(top.rows.iter().all(|row| row.total_tokens == CALL_TOTAL));

    let (task_records, _) = db.cost_records_for_work_item_with_revisions(&task.id).unwrap();
    let report = build_task_cost_report(&task.id, None, "Owner", &task_records, true, 2_000);
    assert_eq!(
        report.overall.total_tokens,
        2 * CALL_TOTAL,
        "the task and its revision, not the unowned call"
    );
}

#[test]
fn rows_grouped_by_spend_class_count_a_call_as_overhead() {
    let (_dir, db) = open_db();
    record(&db, &call("loose", "planner", None, None));

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(1_000)
        .until_epoch_s(2_000)
        .generated_at_epoch_s(2_000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .group_by(vec![boss_protocol::UsageDimension::SpendClass])
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);

    let groups: Vec<(&str, i64)> = report
        .groups
        .iter()
        .map(|group| (group.key[0].value.as_str(), group.measurement.total_tokens))
        .collect();
    assert_eq!(groups, [("overhead", CALL_TOTAL)]);
}

#[test]
fn the_stage_breakdown_groups_calls_apart_except_review_guides() {
    let (_dir, db) = open_db();
    record(&db, &call("loose", "planner", None, None));
    record(&db, &call("guide", "review_guide", None, None));

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(1_000)
        .until_epoch_s(2_000)
        .generated_at_epoch_s(2_000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let report = boss_usage_report::build_usage_stage_breakdown_report(&query, &records, None);

    let buckets: Vec<(&str, i64)> = report
        .buckets
        .iter()
        .map(|bucket| (bucket.bucket.as_str(), bucket.measurement.total_tokens))
        .collect();
    assert_eq!(buckets, [("review", CALL_TOTAL), ("utility-calls", CALL_TOTAL)]);
}

#[test]
fn a_call_with_missing_usage_is_unmeasured_rather_than_zero() {
    let (_dir, db) = open_db();
    record(
        &db,
        &UtilityCallUsageInput::builder()
            .call_id("silent")
            .utility_task("planner")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(1_500)
            .build(),
    );
    let records = db.cost_records_for_window(1_000, 2_000).unwrap();
    let window = build_window_cost_report(1_000, 2_000, &records, true, 2_000);
    assert_eq!(window.overall.total_tokens, 0);
    assert_eq!(window.overall.runs_total, 1);
    assert_eq!(window.overall.input_tokens, None);
    assert!(!window.overall.usage_unavailable.is_empty());
}

#[test]
fn both_experiment_arms_include_their_families_utility_spend() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let mut roots = Vec::new();
    for (name, arms) in [("treated", TREATED), ("control", CONTROL)] {
        let root = create_test_chore(&db, &product, name);
        raw(&db)
            .execute(
                "UPDATE tasks SET pr_url=?2, status='in_review' WHERE id=?1",
                params![root.id, PR],
            )
            .unwrap();
        let execution = create_ready_chore_execution(&db, &root.id);
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver("claude")
                .model("model")
                .experiment_arms(arms)
                .build(),
        )
        .unwrap();
        roots.push((root, arms));
    }
    // Treated family: two review-guide calls. Control family: one.
    record(&db, &call("t1", "review_guide", Some(&roots[0].0.id), Some(TREATED)));
    record(&db, &call("t2", "review_guide", Some(&roots[0].0.id), Some(TREATED)));
    record(&db, &call("c1", "review_guide", Some(&roots[1].0.id), Some(CONTROL)));
    for (root, _) in &roots {
        db.mark_chore_pr_merged(&root.id, PR).unwrap();
    }

    let families = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let outcomes = build_experiment_outcomes(Some("alpha"), &families);
    let merged_tokens = |arm: &str| {
        outcomes
            .arms
            .iter()
            .find(|a| a.arm == arm)
            .unwrap()
            .outcomes
            .merged_cost
            .total_tokens
    };
    assert_eq!(merged_tokens("treatment"), 2 * CALL_TOTAL);
    assert_eq!(merged_tokens("control"), CALL_TOTAL);
}

/// A pre-merge review batch of `root` whose supervisor is `execution`.
fn first_round_review(db: &WorkDb, root: &str, execution: &str) {
    let conn = raw(db);
    conn.execute(
        "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
            pr_number, pr_url, status, target_sha, updated_at)
         VALUES ('batch', ?1, 'base', '{}', '1000', 'pre_merge', 1, ?2, 'completed', 'head', '1000')",
        params![root, PR],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_batch_members (id, batch_id, attempt, created_at, provider_effort,
            requested_driver, resolved_model, role, status, updated_at, execution_id)
         VALUES ('member', 'batch', 1, '1000', 'high', 'claude', 'model', 'supervisor', 'reported', '1000', ?1)",
        [execution],
    )
    .unwrap();
}

#[test]
fn utility_spend_follows_its_owners_pr_outcome_and_its_source_executions_review_round() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Merged owner");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_url=?2, status='in_review' WHERE id=?1",
            params![task.id, PR],
        )
        .unwrap();
    let review = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&review.id)
            .driver("claude")
            .model("model")
            .experiment_arms(TREATED)
            .build(),
    )
    .unwrap();
    first_round_review(&db, &task.id, &review.id);
    let mut sourced = call("sourced", "review_guide", Some(&task.id), Some(TREATED));
    sourced.source_execution_id = Some(review.id.clone());
    record(&db, &sourced);
    record(&db, &call("unsourced", "live_status", Some(&task.id), None));
    record(&db, &call("loose", "planner", None, None));
    db.mark_chore_pr_merged(&task.id, PR).unwrap();

    let records = db.cost_records_for_window(1_000, 2_000).unwrap();
    let provenance = |kind: &str| {
        let record = records.iter().find(|r| r.execution_kind == kind).unwrap();
        (record.pr_outcome.as_deref(), record.review_round)
    };
    let first_round = Some(ReviewYieldPhase::PreMergeRound1);
    assert_eq!(provenance("utility:review_guide"), (Some("merged"), first_round));
    assert_eq!(provenance("utility:live_status"), (Some("merged"), None));
    assert_eq!(provenance("utility:planner"), (Some("none"), None));

    let window = build_window_cost_report(1_000, 2_000, &records, true, 2_000);
    let outcome_tokens = |label: &str| {
        window
            .by_pr_outcome
            .iter()
            .find(|bucket| bucket.label == label)
            .map(|bucket| bucket.measurement.total_tokens)
    };
    assert_eq!(outcome_tokens("merged"), Some(2 * CALL_TOTAL));
    assert_eq!(outcome_tokens("none"), Some(CALL_TOTAL));
    assert_eq!(window.overall.total_tokens, 3 * CALL_TOTAL);

    let usage = db.usage_records_for_window(1_000, 2_000).unwrap();
    let usage_of = |kind: &str| {
        let run = usage.runs.iter().find(|r| r.execution_kind == kind).unwrap();
        (
            run.cost_attribution.pr_outcome.as_deref(),
            run.cost_attribution.review_round,
        )
    };
    assert_eq!(usage_of("utility:review_guide"), (Some("merged"), first_round));
    assert_eq!(usage_of("utility:planner"), (Some("none"), None));

    let families = db.family_outcome_records(Some("alpha"), None, None).unwrap();
    let rounds = build_experiment_outcomes(Some("alpha"), &families)
        .arms
        .into_iter()
        .find(|arm| arm.arm == "treatment")
        .unwrap()
        .outcomes
        .review_round_tokens;
    assert_eq!(rounds.len(), 1);
    assert_eq!(
        (rounds[0].round, rounds[0].review_tokens + rounds[0].revision_tokens),
        (ReviewYieldPhase::PreMergeRound1, CALL_TOTAL as u64)
    );
}
