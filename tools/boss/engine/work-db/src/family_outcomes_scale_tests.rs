use super::*;
use std::time::{Duration, Instant};

const EXPERIMENT: &str = "claude_lean_environment_v2";
/// Families seeded by `fixtures/experiment-comparison-scale.sql`; they open one per
/// day-of-year bucket (`i % 365` days before `NOW`), so the 7-day window holds the
/// buckets 0..=7.
const SCALE_FAMILIES: usize = 5_000;
const NOW: i64 = 1796700000;

fn families_in_window(since: Option<i64>) -> usize {
    (1..=SCALE_FAMILIES)
        .filter(|i| since.is_none() || (i % 365) <= 7)
        .count()
}

#[test]
fn fallback_comparison_preserves_both_execution_paths_and_missing_detail() {
    let (_dir, db) = crate::test_support::open_db();
    let conn = db.connect().unwrap();
    conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
    conn.execute_batch(
        r#"
        INSERT INTO ci_remediations(id, product_id, work_item_id, pr_url, pr_number, head_branch,
            head_sha_at_trigger, attempt_kind, consumes_budget, failed_checks, status, created_at,
            revision_task_id, failure_detail)
        SELECT 'fallback-'||n, 'prod_seed_boss', 'task_seed_b_chain_root', 'https://github.com/example/boss/pull/102',
            102, 'branch', 'head-'||n, 'fix', 1, '[]', 'completed', '1', 'task_seed_b_rev1', detail
        FROM (SELECT 1 n, NULL detail UNION ALL SELECT 2, 'invalid' UNION ALL SELECT 3, '{"ok":false}'
              UNION ALL SELECT 4, '{"ok":true}');
        UPDATE work_executions SET experiment_arms='{"ci_fix_detailed_brief":"treatment"}'
            WHERE work_item_id='task_seed_b_rev1';
    "#,
    )
    .unwrap();
    let ids = r#"["task_seed_b_chain_root"]"#;
    let count = || {
        count_by_family(&conn, &fallback_counts_sql(), ids)
            .unwrap()
            .get("task_seed_b_chain_root")
            .copied()
            .unwrap_or(0)
    };
    assert_eq!(
        count(),
        3,
        "NULL, invalid and failed details count, successful detail does not"
    );
    conn.execute_batch(
        r#"
        UPDATE work_executions SET kind='ci_remediation', experiment_arms='{"ci_fix_detailed_brief":"treatment"}'
            WHERE work_item_id='task_seed_b_chain_root';
    "#,
    )
    .unwrap();
    assert_eq!(count(), 3, "both matching execution paths count each attempt once");
    conn.execute_batch("UPDATE ci_remediations SET revision_task_id=NULL")
        .unwrap();
    assert_eq!(count(), 3, "legacy remediation executions match without a revision");
    for arms in [
        None,
        Some("invalid"),
        Some("{}"),
        Some(r#"{"ci_fix_detailed_brief":"control"}"#),
    ] {
        conn.execute("UPDATE work_executions SET experiment_arms=?1", [arms])
            .unwrap();
        assert_eq!(count(), 0, "only recorded treatment counts: {arms:?}");
    }
}

#[test]
fn comparison_at_scale() {
    let (_dir, db) = crate::test_support::open_db();
    let conn = db.connect().unwrap();
    conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
    conn.execute_batch(include_str!("../fixtures/experiment-comparison-scale.sql"))
        .unwrap();
    let ids = serde_json::to_string(
        &(1..=SCALE_FAMILIES)
            .map(|i| format!("scale-root-{i}"))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let query = fallback_counts_sql();
    let plan = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap()
        .query_map([&ids], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    eprintln!("FALLBACK PLAN: {}", plan.join("\n"));
    assert!(
        !plan
            .iter()
            .any(|step| step.starts_with("SCAN e") || step.starts_with("SCAN t ")),
        "{plan:?}"
    );
    assert!(plan.iter().any(|step| step == "MULTI-INDEX OR"), "{plan:?}");
    assert!(
        plan.iter()
            .any(|step| step.contains("SEARCH e USING INDEX") && step.contains("work_item_id=?")),
        "{plan:?}"
    );
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(|event| {
            if let rusqlite::trace::TraceEvent::Profile(statement, elapsed) = event
                && elapsed.as_millis() >= 20
            {
                eprintln!("PROFILE {elapsed:?}: {}", statement.sql());
            }
        }),
    );
    drop(conn);
    for (label, since) in [("7d", Some(NOW - 7 * 86400)), ("all-time", None)] {
        let start = Instant::now();
        let families = db.family_outcome_records(Some(EXPERIMENT), since, None).unwrap();
        let family_elapsed = start.elapsed();
        let events = db.experiment_event_records(EXPERIMENT, since, None).unwrap();
        eprintln!(
            "COMPARISON {label}: families={family_elapsed:?}, total={:?}, {} families, {} events",
            start.elapsed(),
            families.len(),
            events.len()
        );
        let generated: Vec<_> = families
            .iter()
            .filter(|f| f.family_root.starts_with("scale-root-"))
            .collect();
        let expected = families_in_window(since);
        assert_eq!(generated.len(), expected);
        for family in generated {
            assert_eq!(family.ci_fix_fallbacks, 1);
            assert_eq!(family.revisions, 1);
            assert_eq!(family.launch_arms.len(), 4);
            assert_eq!(family.runs.len(), 8, "includes revision, reviewer and guide runs");
        }
        assert_eq!(
            events.iter().filter(|e| e.run.run_id.starts_with("scale-run-")).count(),
            expected * 8
        );
        // On this fixture the former cross-table fallback query alone took ~94 s
        // (measured once, 7d and all-time reads both pay it), and the fixed code
        // reads in ~0.2 s (7d) / ~1.7 s (all-time) on an unloaded machine. The bounds
        // sit between the two with headroom for loaded CI, so reintroducing the
        // task scan fails here as well as in the plan assertions above.
        let budget = if since.is_some() {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(4)
        };
        assert!(start.elapsed() < budget, "{label} comparison exceeded the scale budget");
    }
}
