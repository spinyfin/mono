//! Persisted utility-call spend through the public cost builders: window,
//! top, task (with revisions) and the experiment family readout each count a
//! call exactly once, with nothing from a work run or execution behind it.

use super::raw;
use crate::cost_report::outcomes::build_experiment_outcomes;
use crate::cost_report::{build_task_cost_report, build_top_cost_report, build_window_cost_report};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::utility_call_usage::UtilityCallUsageInput;
use crate::work::{ExecutionLaunchRecord, WorkDb};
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
