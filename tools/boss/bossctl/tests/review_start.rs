//! Assert review-start output and exit status against a private RPC fixture.

use boss_engine::work::PRE_MERGE_BATCH_RESERVATION_UNITS;
use boss_protocol::{FrontendEvent, FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const COLD_START_BOUND: std::time::Duration = std::time::Duration::from_secs(45);

async fn review_start(response: FrontendEvent) -> std::process::Output {
    // Each invocation owns a distinct socket, including concurrent tests.
    let socket = std::env::temp_dir().join(format!("review-{}.sock", unique_id()));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (connected_tx, mut connected_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut connected_tx = Some(connected_tx);
        // Discovery first probes connectivity without writing a request.
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            if let Some(connected_tx) = connected_tx.take() {
                let _ = connected_tx.send(());
            }
            let (reader, mut writer) = stream.into_split();
            let Some(line) = BufReader::new(reader).lines().next_line().await.unwrap() else {
                continue;
            };
            let request: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
            assert!(matches!(request.payload, FrontendRequest::TriggerPrReview {
                pr_number: 42, repo: Some(ref repo),
            } if repo == "example/repo"));
            let response = FrontendEventEnvelope::response(request.request_id, response);
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
            break;
        }
    });
    let mut command = tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap());
    command.args([
        "--socket-path",
        socket.to_str().unwrap(),
        "review",
        "start",
        "--pr",
        "42",
        "--repo",
        "example/repo",
    ]);
    command.kill_on_drop(true);
    let output = command.output();
    tokio::pin!(output);
    // The RPC deadline starts when the client reaches the fixture. The first
    // exec of a freshly linked bossctl is an OS cold start that, on a host
    // running many other fresh test binaries, has been measured above 15s
    // before `main` runs; that latency is not the behaviour under test. The
    // cold start still gets its own bound, below Bazel's 60s target timeout,
    // so a client that never connects fails here with a located message
    // instead of as a generic target timeout.
    let exited_early = tokio::time::timeout(COLD_START_BOUND, async {
        tokio::select! {
            biased;
            _ = &mut connected_rx => None,
            result = &mut output => Some(result.unwrap()),
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bossctl did not reach the fixture within {COLD_START_BOUND:?}"));
    let output = match exited_early {
        // The client exited without reaching the fixture; the caller's
        // assertions report its status and stderr.
        Some(output) => {
            server.abort();
            output
        }
        None => {
            let output = tokio::time::timeout(std::time::Duration::from_secs(15), output)
                .await
                .unwrap()
                .unwrap();
            server.await.unwrap();
            output
        }
    };
    std::fs::remove_file(socket).unwrap();
    output
}

fn unique_id() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[tokio::test]
async fn review_start_capacity_error_exits_nonzero_and_names_the_reason() {
    let reason = format!(
        "cannot start review batch: review-pool reservation capacity exhausted \
         (requires {PRE_MERGE_BATCH_RESERVATION_UNITS} units)"
    );
    let output = review_start(FrontendEvent::WorkError {
        message: reason.clone(),
    })
    .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(&reason), "{stderr}");
}

#[tokio::test]
async fn review_start_renders_admitted_active_and_legacy_reviews() {
    for (batch, active, heading) in [
        (
            true,
            false,
            "admitted review batch batch-example (generation 2) - 3 reviewers",
        ),
        (
            true,
            true,
            "re-evaluated existing review batch batch-example (generation 2); eligible pending members queued for dispatch",
        ),
        (false, false, "re-enqueued review for PR #42"),
    ] {
        let execution = boss_protocol::WorkExecution::builder()
            .id("exec-one")
            .work_item_id("chore-example")
            .repo_remote_url("https://github.com/example/repo")
            .kind(boss_protocol::ExecutionKind::PrReview)
            .status(boss_protocol::ExecutionStatus::Ready)
            .created_at("1700000000")
            .branch_naming(boss_protocol::BranchNaming::BossExecPrefix)
            .build();
        let output = review_start(FrontendEvent::PrReviewTriggered {
            execution,
            work_item_id: "chore-example".into(),
            pr_url: "https://github.com/example/repo/pull/42".into(),
            batch_id: batch.then(|| "batch-example".into()),
            batch_generation: batch.then_some(2),
            batch_execution_ids: if batch {
                vec!["exec-one".into(), "exec-two".into(), "exec-three".into()]
            } else {
                vec![]
            },
            already_active: active,
        })
        .await;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let executions = if batch {
            "  execution: exec-one\n  execution: exec-two\n  execution: exec-three\n"
        } else {
            "  execution: exec-one  [ready]\n"
        };
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "{heading}\n  work item: chore-example\n  pr url:    https://github.com/example/repo/pull/42\n{executions}"
            )
        );
    }
}

#[test]
fn review_stats_reports_seeded_scope_decisions_with_filters_and_median_tta() {
    let dir = std::env::temp_dir().join(format!("bossctl-review-stats-{}", unique_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("state.db");
    let db = boss_engine::work::WorkDb::open(db_path).unwrap();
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
    drop(db);

    let bin = std::env::var("BOSSCTL_TEST_BINARY").unwrap();
    let json_out = std::process::Command::new(&bin)
        .args([
            "--json",
            "review",
            "stats",
            "--state-root",
            dir.to_str().unwrap(),
            "--product",
            "alpha",
            "--since",
            "1699999000",
        ])
        .output()
        .unwrap();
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

    let text_out = std::process::Command::new(&bin)
        .args(["review", "stats", "--state-root", dir.to_str().unwrap()])
        .output()
        .unwrap();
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

    let _ = std::fs::remove_dir_all(&dir);
}
