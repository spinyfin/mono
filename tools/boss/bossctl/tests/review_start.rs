//! Assert review-start output and exit status against the Engine fixture.

use boss_work_db::{PRE_MERGE_BATCH_RESERVATION_UNITS, WorkDb};
use bossctl_test_support::engine::{Engine, bossctl};

async fn start_engine() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db).await;
    (dir, engine)
}

async fn review_start(engine: &Engine, pr: i64, repo: Option<&str>) -> std::process::Output {
    let socket = engine.frontend.to_str().unwrap().to_owned();
    let pr = pr.to_string();
    let mut args = vec!["--socket-path", socket.as_str(), "review", "start", "--pr", pr.as_str()];
    if let Some(repo) = repo {
        args.extend(["--repo", repo]);
    }
    bossctl(&args, &[]).await
}

#[tokio::test]
async fn review_start_capacity_error_exits_nonzero_and_names_the_reason() {
    let (_dir, engine) = start_engine().await;
    let reason = format!(
        "cannot start review batch: review-pool reservation capacity exhausted \
         (requires {PRE_MERGE_BATCH_RESERVATION_UNITS} units)"
    );
    let output = review_start(&engine, 1, None).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(&reason), "{stderr}");
    assert!(stderr.contains("engine rejected review start:"), "{stderr}");
    engine.stop().await;
}

#[tokio::test]
async fn review_start_renders_admitted_active_and_legacy_reviews() {
    let (_dir, engine) = start_engine().await;
    for (pr, heading, executions) in [
        (
            42,
            "admitted review batch batch-example (generation 2) - 3 reviewers",
            "  execution: exec-one\n  execution: exec-two\n  execution: exec-three\n",
        ),
        (
            43,
            "re-evaluated existing review batch batch-example (generation 2); eligible pending members queued for dispatch",
            "  execution: exec-one\n  execution: exec-two\n  execution: exec-three\n",
        ),
        (44, "re-enqueued review for PR #44", "  execution: exec-one  [ready]\n"),
    ] {
        let output = review_start(&engine, pr, Some("example/repo")).await;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "{heading}\n  work item: chore-example\n  pr url:    https://github.com/example/repo/pull/{pr}\n{executions}"
            )
        );
    }
    engine.stop().await;
}

#[tokio::test]
async fn review_stats_reports_seeded_scope_decisions_with_filters_and_median_tta() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    let db_path = dir.join("state.db");
    let db = WorkDb::open(db_path).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "INSERT INTO products (id, name, slug, status, created_at, updated_at)
            VALUES ('prod_a', 'Alpha', 'alpha', 'active', '1', '1'),
                   ('prod_b', 'Beta', 'beta', 'active', '1', '1');
         INSERT INTO pr_review_scope_decisions
            (id, product_id, work_item_id, decision_task_id, proposal_id, pr_number, review_round,
             finding_id, finding_file, finding_title, finding_key, severity, scope_reason,
             trigger_a, trigger_b, trigger_c, trigger_d, answer, raised_at, answered_at)
         VALUES
            ('rsd_1', 'prod_a', 'task_1', 'dec_1', 'prop_1', 101, 1,
             'C1', 'src/store.rs', 'Reconcile stored bouts', 'src/store.rs' || char(0) || 'reconcile stored bouts',
             'high', 'A+C', 1, 0, 1, 0, 'dropped', 1700000000, 1700000120),
            ('rsd_2', 'prod_a', 'task_1', 'dec_1', 'prop_1', 101, 1,
             'C2', 'src/webhook.rs', 'Add Slack webhook', 'src/webhook.rs' || char(0) || 'add slack webhook',
             'medium', 'B', 0, 1, 0, 0, 'follow_up', 1700000000, 1700000300),
            ('rsd_3', 'prod_a', 'task_2', 'dec_2', 'prop_2', 102, 2,
             'C1', 'src/big.rs', 'Large refactor', 'src/big.rs' || char(0) || 'large refactor',
             'high', 'D', 0, 0, 0, 1, 'in_scope', 1700001000, 1700001210),
            ('rsd_4', 'prod_b', 'task_3', 'dec_3', 'prop_3', 201, 1,
             'C1', 'src/db.rs', 'Backfill old rows', 'src/db.rs' || char(0) || 'backfill old rows',
             'critical', 'A', 1, 0, 0, 0, 'in_scope', 1699000000, 1699000060);",
    )
    .unwrap();
    drop(conn);
    let engine = Engine::start(dir, db).await;

    let json_out = bossctl(
        &[
            "--json",
            "review",
            "stats",
            "--state-root",
            dir.to_str().unwrap(),
            "--product",
            "alpha",
            "--since",
            "1699999000",
        ],
        &[],
    )
    .await;
    assert!(
        json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["products"].as_array().unwrap().len(), 1);
    let alpha = &parsed["products"][0];
    assert_eq!(alpha["product_slug"], "alpha");
    assert_eq!(alpha["decisions_raised"], 2);
    assert_eq!(alpha["findings_held"], 3);
    assert_eq!(alpha["by_trigger"]["a"], 1);
    assert_eq!(alpha["by_trigger"]["b"], 1);
    assert_eq!(alpha["by_trigger"]["c"], 1);
    assert_eq!(alpha["by_trigger"]["d"], 1);
    assert_eq!(alpha["by_answer"]["in_scope"], 1);
    assert_eq!(alpha["by_answer"]["dropped"], 1);
    assert_eq!(alpha["by_answer"]["follow_up"], 1);
    assert_eq!(alpha["by_answer"]["unanswered"], 0);
    assert_eq!(alpha["by_trigger_answer"]["a"]["dropped"], 1);
    assert_eq!(alpha["by_trigger_answer"]["c"]["dropped"], 1);
    assert_eq!(alpha["by_trigger_answer"]["d"]["in_scope"], 1);
    assert_eq!(alpha["by_trigger_answer"]["d"]["dropped"], 0);
    // Answered latencies for alpha: 120s, 210s and 300s -> median 210s.
    assert_eq!(alpha["median_time_to_answer_secs"], 210);

    let text_out = bossctl(&["review", "stats", "--state-root", dir.to_str().unwrap()], &[]).await;
    assert!(
        text_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let stdout = String::from_utf8(text_out.stdout).unwrap();
    assert!(stdout.contains("alpha"), "{stdout}");
    assert!(stdout.contains("beta"), "{stdout}");
    assert!(stdout.contains("TOTAL"), "{stdout}");
    assert!(stdout.contains("alpha D 1 0 0 0"), "{stdout}");
    assert!(stdout.contains("alpha A 0 1 0 0"), "{stdout}");
    assert_eq!(engine.reads(), 2, "both reads go to the engine");
    engine.stop().await;
}
