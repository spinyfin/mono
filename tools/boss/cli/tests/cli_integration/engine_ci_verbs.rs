//! End-to-end coverage for the `boss engine ci …` and
//! `boss engine attempts …` verb families (design Phase 11 #35/#36
//! of `merge-conflict-handling-in-review.md`). Spawns an in-process
//! engine, seeds `ci_remediations` rows via the engine library's
//! `WorkDb`, and drives the `boss` binary through:
//!
//!   - `boss engine ci list` (with and without filters, JSON + text)
//!   - `boss engine ci show <attempt-id>`
//!   - `boss engine ci abandon <attempt-id>`
//!   - `boss engine ci retry <work-item-id-or-attempt-id>`
//!   - `boss engine ci budget show / set / set --clear`
//!   - `boss engine attempts list` (unified, including `--background`)
//!
//! These are the acceptance tests called out by the work item:
//! "snapshot tests on CLI" / "list shows entries from all three
//! subsystems with correct `kind` column."

use anyhow::Result;
use boss_client::BossClient;
use boss_engine::ladder_lease_registry;
use boss_engine::work::{CiRemediationInsertInput, ConflictResolutionInsertInput, WorkDb};
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use boss_host_execution::types::CubeWorkspaceLease;
use boss_protocol::{CreateChoreInput, WorkItemPatch};
use boss_work_db_fixtures::WorkDbFixtures;

use common::{run_boss, run_boss_expect_failure, run_boss_human};
use harness::{TestEngine, create_product};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_show_exposes_merge_state_and_ordered_history_after_request_ends() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Merge history").await?;
    let db = engine.db()?;
    let chore = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Merge history")
            .autostart(false)
            .build(),
    )?;
    let pr = "https://github.com/test/boss/pull/42";
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr.into()),
            ..Default::default()
        },
    )?;
    db.record_merge_observation(
        &chore.id,
        MergeLedgerEvent::Requested,
        "merge_when_ready",
        ("human", "app_button", "handle_merge_when_ready"),
    )?;
    let intent = db.record_waiting_merge_intent(&chore.id, pr, "approved-head")?;
    let pending = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(pending["merge_intent_state"]["state"], "pending");
    let since = pending["merge_intent_state"]["since"].as_str().expect("ISO-8601 since");
    assert!(since.ends_with('Z') && since.contains('T'), "{since}");
    assert_ne!(since, intent.requested_at, "epoch seconds are not the output format");
    assert_eq!(pending["merge_intent_state"]["waiting_on"], "waiting_for_checks");
    db.end_merge_intent(
        &intent.id,
        &boss_engine::work::MergeIntentEnd {
            status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Merge paused: the PR changed. Review the new commits, then merge again.".into()),
            decided_head_sha: Some("new-head".into()),
        },
    )?;
    let ended = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(
        ended["merge_intent_state"],
        serde_json::json!({"state": "none", "since": null, "waiting_on": null})
    );
    let events = ended["merge_intent_history"].as_array().expect("ordered merge history");
    assert_eq!(
        events
            .iter()
            .map(|event| event["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["requested", "accepted", "deferred", "cleared"]
    );
    assert_eq!(events[0]["surface"], "app_button");
    assert_eq!(events[0]["actor"], "human");
    assert_eq!(events[3]["head_sha"], "new-head");
    for event in events {
        assert!(event["timestamp"].is_string());
        assert!(event["code_path"].is_string());
        assert!(event["reason"].is_string());
    }
    let text = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(text.contains("Merge intent history"));
    assert!(text.contains("the PR changed"));
    // Direct submissions are recorded before their standing request. The
    // newer accepted event must not hide the already-live queue submission.
    db.record_github_merge_intent(
        boss_engine::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(&chore.id)
            .pr_url(pr)
            .head_sha("new-head")
            .build(),
        "queued",
    )?;
    db.record_merge_intent(&chore.id, pr, Some("new-head"))?;
    let queued = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(queued["merge_intent_state"]["waiting_on"], "waiting_for_queue");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_and_chore_show_expose_engine_ci_state_without_github_calls() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "CI state").await?;
    let db = engine.db()?;

    let chore = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Chore with failing CI")
            .autostart(false)
            .build(),
    )?;
    let pr_url = "https://github.com/test/boss/pull/101";
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..Default::default()
        },
    )?;

    // Unpolled PR: ci_state is present with state=unknown, empty checks, null head/timestamp.
    let unpolled = run_boss(engine.socket_str(), &["chore", "show", &chore.id])?;
    assert_eq!(
        unpolled["ci_state"],
        serde_json::json!({
            "state": "unknown",
            "checks": [],
            "head_sha": null,
            "observed_at": null,
        })
    );

    // Seed stored engine CI observation (failing + optional passing + pending check).
    let checks_json = serde_json::json!([
        {
            "name": "buildkite/mono/bazel-build-test",
            "state": "failed",
            "status_label": "failed",
            "conclusion": "FAILURE",
            "target_url": "https://buildkite.com/spinyfin/mono/builds/42",
            "is_required": true
        },
        {
            "name": "lint/optional",
            "state": "passed",
            "status_label": "passed",
            "conclusion": "SUCCESS",
            "is_required": false
        },
        {
            "name": "buildkite/mono/macos-test",
            "state": "pending",
            "status_label": "running",
            "is_required": true
        }
    ])
    .to_string();
    db.update_task_pr_poll_state(
        &chore.id,
        boss_engine::work::PrPollStateInput {
            ci_required_state: "fail",
            review_required_state: "approved",
            ci_required_detail: Some(&checks_json),
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: false,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("BLOCKED"),
            pr_head_sha: Some("deadbeef1234"),
            pr_updated_at: None,
            caller: "test",
        },
    )?;

    // Both `boss task show --json` and `boss chore show --json` expose the exact same ci_state.
    for verb in ["task", "chore"] {
        let shown = run_boss(engine.socket_str(), &[verb, "show", &chore.id])?;
        assert!(
            shown["merge_popover_status"].is_object(),
            "existing merge_popover_status stays intact"
        );
        let ci = &shown["ci_state"];
        assert_eq!(ci["state"], "failing", "{verb}: {ci}");
        assert_eq!(ci["head_sha"], "deadbeef1234", "{verb}: {ci}");
        let observed = ci["observed_at"].as_str().expect("ISO-8601 observed_at");
        assert!(observed.contains('T') && observed.ends_with('Z'), "{observed}");
        let checks = ci["checks"].as_array().expect("checks array");
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0]["name"], "buildkite/mono/bazel-build-test");
        assert_eq!(checks[0]["status"], "failed");
        assert_eq!(checks[0]["conclusion"], "FAILURE");
        assert_eq!(checks[0]["required"], true);
        assert_eq!(checks[1]["name"], "lint/optional");
        assert_eq!(checks[1]["status"], "passed");
        assert_eq!(checks[1]["conclusion"], "SUCCESS");
        assert_eq!(checks[1]["required"], false);
        assert_eq!(checks[2]["name"], "buildkite/mono/macos-test");
        assert_eq!(checks[2]["status"], "running");
        assert!(checks[2]["conclusion"].is_null());
        assert_eq!(checks[2]["required"], true);
    }

    let human = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(human.contains("CI state: failing"), "{human}");
    assert!(human.contains("head=deadbeef1234"), "{human}");
    assert!(human.contains("buildkite/mono/bazel-build-test"), "{human}");

    // Transition stored engine state to pending, then passing, and verify normalized values.
    db.update_task_pr_poll_state(
        &chore.id,
        boss_engine::work::PrPollStateInput {
            ci_required_state: "in_progress",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: false,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("BLOCKED"),
            pr_head_sha: Some("cafebabe5678"),
            pr_updated_at: None,
            caller: "test",
        },
    )?;
    let pending = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(pending["ci_state"]["state"], "pending");
    assert_eq!(pending["ci_state"]["head_sha"], "cafebabe5678");

    db.update_task_pr_poll_state(
        &chore.id,
        boss_engine::work::PrPollStateInput {
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: false,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("CLEAN"),
            pr_head_sha: Some("cafebabe5678"),
            pr_updated_at: None,
            caller: "test",
        },
    )?;
    let passing = run_boss(engine.socket_str(), &["chore", "show", &chore.id])?;
    assert_eq!(passing["ci_state"]["state"], "passing");
    assert_eq!(passing["ci_state"]["head_sha"], "cafebabe5678");

    // Task without a PR omits ci_state.
    let no_pr = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("No PR")
            .autostart(false)
            .build(),
    )?;
    let shown_no_pr = run_boss(engine.socket_str(), &["task", "show", &no_pr.id])?;
    assert!(shown_no_pr.get("ci_state").is_none(), "{shown_no_pr}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_state_does_not_attribute_prior_head_checks_after_head_moving_writers() -> Result<()> {
    struct AlwaysOpenPr;
    impl boss_engine::work::PrStateChecker for AlwaysOpenPr {
        fn check(&self, _pr_url: &str) -> Result<boss_engine::work::PrOpenState> {
            Ok(boss_engine::work::PrOpenState::Open)
        }
    }

    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "CI head move").await?;
    let db = engine.db()?;
    let pr_url = "https://github.com/test/boss/pull/999";
    let chore = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("PR with moving head")
            .autostart(false)
            .build(),
    )?;
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..Default::default()
        },
    )?;

    let checks_json = serde_json::json!([{
        "name": "buildkite/mono/bazel-build-test",
        "state": "failed",
        "status_label": "failed",
        "conclusion": "FAILURE",
        "is_required": true
    }])
    .to_string();

    // 1. Poll head A with a failing check.
    db.update_task_pr_poll_state(
        &chore.id,
        boss_engine::work::PrPollStateInput {
            ci_required_state: "fail",
            review_required_state: "approved",
            ci_required_detail: Some(&checks_json),
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: false,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("BLOCKED"),
            pr_head_sha: Some("head_a"),
            pr_updated_at: None,
            caller: "test",
        },
    )?;
    let polled_a = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(polled_a["ci_state"]["state"], "failing");
    assert_eq!(polled_a["ci_state"]["head_sha"], "head_a");
    assert_eq!(polled_a["ci_state"]["checks"].as_array().unwrap().len(), 1);
    assert!(polled_a["ci_state"]["observed_at"].is_string());

    // 2. Writer 1 (`set_pr_status_observation`): move head A -> head B without
    // polling CI. A's checks and observed_at must not appear as B's.
    db.set_pr_status_observation(&chore.id, "mergeable", Some("CLEAN"), Some("head_b"), "2000000000")?;
    let after_refresh = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(
        after_refresh["ci_state"],
        serde_json::json!({
            "state": "unknown",
            "checks": [],
            "head_sha": null,
            "observed_at": null,
        })
    );

    // 3. Poll head B with a failing check, then move head B -> head C via
    // Writer 2 (`record_live_pr_head_in_tx` inside review-verdict apply),
    // which deliberately keeps `ci_required_state = 'fail'` on the row.
    db.update_task_pr_poll_state(
        &chore.id,
        boss_engine::work::PrPollStateInput {
            ci_required_state: "fail",
            review_required_state: "approved",
            ci_required_detail: Some(&checks_json),
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: false,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("BLOCKED"),
            pr_head_sha: Some("head_b"),
            pr_updated_at: None,
            caller: "test",
        },
    )?;
    let generation = db.pr_head_observation_generation(&chore.id)?;
    let batch_id = "batch_ci_head_c";
    let proposal_id = "prp_ci_head_c";
    let sup_exec = db.create_execution(
        boss_protocol::CreateExecutionInput::builder()
            .work_item_id(&chore.id)
            .kind(boss_protocol::ExecutionKind::PrReview)
            .status(boss_protocol::ExecutionStatus::Running)
            .build(),
    )?;
    let verdict_payload = serde_json::json!({
        "batch_id": batch_id,
        "verdict": {
            "batch_id": batch_id,
            "pr_url": pr_url,
            "target_sha": "head_c",
            "phase": "pre_merge",
            "summary": "Clean review on head_c",
            "revision_warranted": false,
            "findings": []
        }
    })
    .to_string();
    let classification_json = serde_json::to_string(
        &boss_protocol::ReviewClassification::builder()
            .changed_files(vec![])
            .complexity_flags(vec![])
            .has_production_code(false)
            .metadata_missing(vec![])
            .production_languages(vec![])
            .profile(boss_protocol::ReviewProfile::Light)
            .subsystem_buckets(vec![])
            .build(),
    )?;
    {
        let conn = db.connect()?;
        conn.execute(
            "INSERT INTO pr_review_batches(id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at)
             VALUES (?1, ?2, 'base', ?3, '1', 'pre_merge', 999, ?4, 'applying', 'head_c', '1')",
            [batch_id, chore.id.as_str(), classification_json.as_str(), pr_url],
        )?;
        conn.execute(
            "INSERT INTO worker_proposals(id, execution_id, work_item_id, kind, state, payload_json, created_at, idempotency_key)
             VALUES (?1, ?2, ?3, 'review_verdict', 'proposed', ?4, '1', 'idem_ci_head_c')",
            [proposal_id, sup_exec.id.as_str(), chore.id.as_str(), verdict_payload.as_str()],
        )?;
    }
    db.apply_observed_review_verdict_proposal_reporting(
        proposal_id,
        &AlwaysOpenPr,
        boss_engine::work::ReviewVerdictObservation {
            inputs: db.review_verdict_comparison(proposal_id)?,
            head_observation_generation: generation,
            freshness: Some(boss_engine::work::PreMergeTargetFreshness::Current),
            deletions: Some(vec![]),
            severity_gate_bar: Default::default(),
            post_merge_pr_metadata_followup_completion: true,
        },
    )?;

    // Row still has `ci_required_state = 'fail'` on `pr_head_sha = 'head_c'`,
    // yet `ci_state` must NOT present head_b's failing state or checks as head_c's.
    let (stored_head, stored_ci_state): (Option<String>, Option<String>) = db.connect()?.query_row(
        "SELECT pr_head_sha, ci_required_state FROM tasks WHERE id = ?1",
        [&chore.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(stored_head.as_deref(), Some("head_c"));
    assert_eq!(stored_ci_state.as_deref(), Some("fail"));

    let after_verdict = run_boss(engine.socket_str(), &["chore", "show", &chore.id])?;
    assert_eq!(
        after_verdict["ci_state"],
        serde_json::json!({
            "state": "unknown",
            "checks": [],
            "head_sha": null,
            "observed_at": null,
        })
    );

    // 4. Polling head C — even with the same failing check — binds the
    // snapshot to head C and exposes it again.
    db.update_task_pr_poll_state(
        &chore.id,
        boss_engine::work::PrPollStateInput {
            ci_required_state: "fail",
            review_required_state: "approved",
            ci_required_detail: Some(&checks_json),
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: false,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("BLOCKED"),
            pr_head_sha: Some("head_c"),
            pr_updated_at: None,
            caller: "test",
        },
    )?;
    let polled_c = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(polled_c["ci_state"]["state"], "failing");
    assert_eq!(polled_c["ci_state"]["head_sha"], "head_c");
    assert_eq!(polled_c["ci_state"]["checks"].as_array().unwrap().len(), 1);
    assert!(polled_c["ci_state"]["observed_at"].is_string());
    Ok(())
}

/// Seed a chore plus one CI remediation row directly through the
/// engine's `WorkDb`. Returns `(chore_id, attempt_id)`.
fn seed_chore_with_ci_attempt(
    db: &WorkDb,
    product_id: &str,
    name: &str,
    pr_number: i64,
    attempt_kind: &str,
    head_sha: &str,
) -> Result<(String, String)> {
    let chore = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(product_id)
            .name(name)
            .autostart(false)
            .build(),
    )?;
    let pr_url = format!("https://github.com/test/boss/pull/{pr_number}");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..WorkItemPatch::default()
        },
    )?;
    let consumes_budget = if attempt_kind == "fix" { 1 } else { 0 };
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.to_owned(),
            work_item_id: chore.id.clone(),
            pr_url,
            pr_number,
            head_branch: format!("feature-{pr_number}"),
            head_sha_at_trigger: head_sha.to_owned(),
            attempt_kind: attempt_kind.to_owned(),
            consumes_budget,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })?
        .expect("insert returned new row");
    Ok((chore.id, attempt.id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_list_returns_rows_freshest_first_in_json_and_text() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;

    let (chore_a, _) = seed_chore_with_ci_attempt(&db, &product.id, "chore-list-a", 500, "fix", "head-aaa-1")?;
    let (_chore_b, attempt_b) =
        seed_chore_with_ci_attempt(&db, &product.id, "chore-list-b", 501, "retrigger", "head-bbb-1")?;

    let response = run_boss(engine.socket_str(), &["engine", "ci", "list"])?;
    let attempts = response["attempts"].as_array().expect("attempts array");
    assert_eq!(attempts.len(), 2, "json list must include both rows");
    // The most-recently inserted row should land at index 0.
    assert_eq!(attempts[0]["id"].as_str(), Some(attempt_b.as_str()));
    assert!(
        attempts
            .iter()
            .all(|r| r["product_id"].as_str() == Some(product.id.as_str())),
        "all rows must echo the seed product"
    );

    // Filter by work-item should narrow to one row.
    let by_item = run_boss(engine.socket_str(), &["engine", "ci", "list", "--work-item", &chore_a])?;
    let by_item_attempts = by_item["attempts"].as_array().expect("attempts array");
    assert_eq!(by_item_attempts.len(), 1);
    assert_eq!(by_item_attempts[0]["work_item_id"].as_str(), Some(chore_a.as_str()),);

    // Text mode renders a table with the documented columns + an
    // attempt_kind column for the CI view.
    let text = run_boss_human(engine.socket_str(), &["engine", "ci", "list"])?;
    assert!(text.contains("KIND"), "text output must include KIND column: {text}");
    assert!(text.contains("STATUS"));
    assert!(
        text.contains("retrigger"),
        "text output must show the kind value: {text}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_show_returns_single_row_with_failed_checks_and_log() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;
    let (_, attempt_id) = seed_chore_with_ci_attempt(&db, &product.id, "chore-show", 600, "fix", "head-show-1")?;
    let shown = run_boss(engine.socket_str(), &["engine", "ci", "show", &attempt_id])?;
    assert_eq!(shown["attempt"]["id"].as_str(), Some(attempt_id.as_str()));
    assert_eq!(shown["attempt"]["attempt_kind"].as_str(), Some("fix"));
    assert_eq!(shown["attempt"]["consumes_budget"].as_i64(), Some(1));

    // Unknown id → CliError::Application (exit 6), with a clear message.
    let stderr = run_boss_expect_failure(engine.socket_str(), &["engine", "ci", "show", "cir_does_not_exist"])?;
    assert!(
        stderr.contains("unknown"),
        "expected 'unknown' in stderr, got: {stderr}",
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_abandon_marks_attempt_abandoned() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;
    let (_, attempt_id) = seed_chore_with_ci_attempt(&db, &product.id, "chore-abandon", 700, "fix", "head-abandon-1")?;
    let result = run_boss(
        engine.socket_str(),
        &["engine", "ci", "abandon", &attempt_id, "--reason", "manual_test"],
    )?;
    assert_eq!(result["attempt"]["status"].as_str(), Some("abandoned"));
    assert_eq!(result["attempt"]["failure_reason"].as_str(), Some("manual_test"),);

    // Second call on the already-terminal row must surface an error.
    let stderr = run_boss_expect_failure(
        engine.socket_str(),
        &["engine", "ci", "abandon", &attempt_id, "--reason", "again"],
    )?;
    assert!(
        stderr.contains("already terminal") || stderr.contains("unknown"),
        "stderr: {stderr}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_retry_accepts_work_item_id_and_attempt_id() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;
    let (chore_id, attempt_id) =
        seed_chore_with_ci_attempt(&db, &product.id, "chore-retry", 800, "fix", "head-retry-1")?;
    db.increment_ci_attempts_used(&chore_id)?;
    db.increment_ci_attempts_used(&chore_id)?;
    db.mark_chore_blocked_ci_failure_exhausted(&chore_id, &format!("https://github.com/test/boss/pull/{}", 800))?;
    assert!(db.get_ci_attempts_used(&chore_id)? >= 2);

    // Call retry with the work-item id.
    let response = run_boss(engine.socket_str(), &["engine", "ci", "retry", &chore_id])?;
    assert_eq!(response["work_item_id"].as_str(), Some(chore_id.as_str()));
    assert_eq!(response["was_exhausted"].as_bool(), Some(true));
    assert_eq!(response["budget"]["used"].as_i64(), Some(0));

    // Second retry: now via the attempt id (the engine resolves it
    // back to the same parent). The counter is already zero and the
    // parent is no longer exhausted.
    let response2 = run_boss(engine.socket_str(), &["engine", "ci", "retry", &attempt_id])?;
    assert_eq!(response2["work_item_id"].as_str(), Some(chore_id.as_str()));
    assert_eq!(response2["was_exhausted"].as_bool(), Some(false));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_budget_show_and_set_round_trips() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;
    let (chore_id, _) = seed_chore_with_ci_attempt(&db, &product.id, "chore-budget", 900, "fix", "head-budget-1")?;

    // Initial: no per-PR override, product default = 3.
    let initial = run_boss(engine.socket_str(), &["engine", "ci", "budget", "show", &chore_id])?;
    assert!(initial["budget"]["per_pr_override"].is_null());
    assert_eq!(initial["budget"]["product_default"].as_i64(), Some(3));
    assert_eq!(initial["budget"]["effective"].as_i64(), Some(3));

    // Set override to 5.
    let set = run_boss(
        engine.socket_str(),
        &["engine", "ci", "budget", "set", &chore_id, "--budget", "5"],
    )?;
    assert_eq!(set["budget"]["per_pr_override"].as_i64(), Some(5));
    assert_eq!(set["budget"]["effective"].as_i64(), Some(5));

    // Set above the cap; engine clamps to 10.
    let clamped = run_boss(
        engine.socket_str(),
        &["engine", "ci", "budget", "set", &chore_id, "--budget", "25"],
    )?;
    assert_eq!(clamped["budget"]["per_pr_override"].as_i64(), Some(10));

    // Clear → product default applies again.
    let cleared = run_boss(
        engine.socket_str(),
        &["engine", "ci", "budget", "set", &chore_id, "--clear"],
    )?;
    assert!(cleared["budget"]["per_pr_override"].is_null());
    assert_eq!(cleared["budget"]["effective"].as_i64(), Some(3));

    // Neither --budget nor --clear → usage error.
    let stderr = run_boss_expect_failure(engine.socket_str(), &["engine", "ci", "budget", "set", &chore_id])?;
    assert!(
        stderr.contains("--budget") || stderr.contains("--clear"),
        "stderr: {stderr}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_attempts_list_includes_all_three_kinds() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;

    // Seed both a CI attempt and a conflict resolution attempt against
    // the same chore.
    let (chore_id, _) = seed_chore_with_ci_attempt(&db, &product.id, "chore-attempts", 1100, "fix", "head-1")?;
    let pr_url = "https://github.com/test/boss/pull/1100".to_owned();
    db.insert_conflict_resolution(ConflictResolutionInsertInput {
        product_id: product.id.clone(),
        work_item_id: chore_id.clone(),
        pr_url,
        pr_number: 1100,
        head_branch: "feature-1100".into(),
        base_branch: "main".into(),
        base_sha_at_trigger: Some("base-1".into()),
        head_sha_before: Some("head-1".into()),
    })?
    .expect("insert");

    let listing = run_boss(engine.socket_str(), &["engine", "attempts", "list"])?;
    let attempts = listing["attempts"].as_array().expect("attempts array");
    let kinds: Vec<&str> = attempts.iter().filter_map(|r| r["kind"].as_str()).collect();
    assert!(kinds.contains(&"ci"), "expected ci kind in {kinds:?}");
    assert!(kinds.contains(&"conflict"), "expected conflict kind in {kinds:?}");
    assert!(
        listing.get("background_work").is_none(),
        "without --background JSON must omit background_work so an empty array cannot read as a live snapshot: {listing}"
    );

    // --kind filter narrows to one subsystem.
    let only_ci = run_boss(engine.socket_str(), &["engine", "attempts", "list", "--kind", "ci"])?;
    let only_ci_rows = only_ci["attempts"].as_array().expect("attempts array");
    assert!(!only_ci_rows.is_empty());
    for r in only_ci_rows {
        assert_eq!(r["kind"].as_str(), Some("ci"));
    }

    // Text mode renders a KIND column.
    let text = run_boss_human(engine.socket_str(), &["engine", "attempts", "list"])?;
    assert!(text.contains("KIND"), "text output must include KIND column: {text}");
    assert!(text.contains("ci"), "text output must surface ci kind: {text}");
    assert!(
        text.contains("conflict"),
        "text output must surface conflict kind: {text}"
    );
    assert!(
        !text.contains("Background work"),
        "history-only human output must stay unchanged without --background: {text}"
    );

    // `--background` with no live snapshot still prints the engine count (0)
    // and leaves the history table in place.
    let empty_snapshot = run_boss(engine.socket_str(), &["engine", "attempts", "list", "--background"])?;
    let empty_background = empty_snapshot["background_work"].as_array().expect("background_work");
    assert!(
        empty_background.is_empty(),
        "no live mechanical rung must yield an empty snapshot: {empty_background:?}"
    );
    let empty_text = run_boss_human(engine.socket_str(), &["engine", "attempts", "list", "--background"])?;
    assert!(
        empty_text.contains("Background work (0)"),
        "human --background must render the engine-provided count: {empty_text}"
    );
    assert!(
        empty_text.contains("KIND"),
        "human --background must keep the history table: {empty_text}"
    );
    Ok(())
}

/// Seed a chore plus one pending conflict-resolution row. Returns
/// `(chore_id, attempt_id)`.
fn seed_chore_with_conflict_attempt(
    db: &WorkDb,
    product_id: &str,
    name: &str,
    pr_number: i64,
) -> Result<(String, String)> {
    let chore = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(product_id)
            .name(name)
            .autostart(false)
            .build(),
    )?;
    let pr_url = format!("https://github.com/test/boss/pull/{pr_number}");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..WorkItemPatch::default()
        },
    )?;
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.to_owned(),
            work_item_id: chore.id.clone(),
            pr_url,
            pr_number,
            head_branch: format!("feature-{pr_number}"),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })?
        .expect("insert returned new row");
    Ok((chore.id, attempt.id))
}

/// Guard that unregisters a lease from the process-wide
/// `ladder_lease_registry` on drop.
///
/// Tests should prefer `snapshot_with_leases` (see `background_work`'s
/// module doc) so they do not share that registry. This test cannot:
/// it goes over RPC to a live engine that reads the process-wide set.
/// Registration is still safe here because the window is kept as tight
/// as possible around the `--background` invocations. The registry is
/// shared by every module of `cli_integration_test`, so no test in that
/// binary may shut down an in-process engine while this lease is
/// registered: `release_all_on_shutdown` would drain the registry and
/// make the `background_work` length assertion flaky. Every
/// `TestEngine::spawn` in this binary starts
/// `ladder_lease_heartbeat::spawn_loop`, whose first pass fires
/// immediately and would `cube_client.heartbeat_lease` every
/// registered lease, including a fabricated id, if another engine
/// started while this lease was still live. The 120s sweep interval
/// makes a later pass unlikely; the prompt drop is what keeps the
/// first-pass race narrow.
struct RegisteredLease(String);

impl Drop for RegisteredLease {
    fn drop(&mut self) {
        ladder_lease_registry::unregister(&self.0);
    }
}

/// Locate `row_needle` in human table output, split on the comfy-table
/// column separator, and return the cell under `header` (trimmed).
fn table_cell<'a>(text: &'a str, row_needle: &str, header: &str) -> &'a str {
    let header_line = text
        .lines()
        .find(|line| line.contains(header))
        .unwrap_or_else(|| panic!("missing header {header:?} in:\n{text}"));
    let row_line = text
        .lines()
        .find(|line| line.contains(row_needle))
        .unwrap_or_else(|| panic!("missing row {row_needle:?} in:\n{text}"));
    let headers: Vec<&str> = header_line.split('|').map(str::trim).collect();
    let cells: Vec<&str> = row_line.split('|').map(str::trim).collect();
    let idx = headers
        .iter()
        .position(|cell| *cell == header)
        .unwrap_or_else(|| panic!("header {header:?} not a column in {header_line:?}"));
    cells
        .get(idx)
        .copied()
        .unwrap_or_else(|| panic!("row {row_line:?} has no cell at {idx}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflict_list_and_show_render_mechanical_rung() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;
    let (_, attempt_id) = seed_chore_with_conflict_attempt(&db, &product.id, "chore-rung", 1200)?;
    db.stamp_conflict_resolution_mechanical_rung(&attempt_id, 1, "cli-rung-lease", "cli-rung-ws")?
        .expect("stamp applied");

    let listing = run_boss(engine.socket_str(), &["engine", "conflicts", "list"])?;
    let attempts = listing["attempts"].as_array().expect("attempts array");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["mechanical_rung_in_flight"].as_i64(), Some(1));

    let text = run_boss_human(engine.socket_str(), &["engine", "conflicts", "list"])?;
    assert!(
        text.contains("MECH RUNG"),
        "human table must include the mechanical-rung column: {text}"
    );
    assert_eq!(
        table_cell(&text, &attempt_id, "MECH RUNG"),
        "1",
        "human table MECH RUNG cell must be the in-flight rung, not a digit from PR/created columns: {text}"
    );

    let shown = run_boss(engine.socket_str(), &["engine", "conflicts", "show", &attempt_id])?;
    assert_eq!(shown["attempt"]["mechanical_rung_in_flight"].as_i64(), Some(1));

    let detail = run_boss_human(engine.socket_str(), &["engine", "conflicts", "show", &attempt_id])?;
    let detail_row = detail
        .lines()
        .find(|line| line.contains("mechanical_rung_in_flight"))
        .unwrap_or_else(|| panic!("human detail must name the field: {detail}"));
    let detail_cells: Vec<&str> = detail_row
        .split('|')
        .map(str::trim)
        .filter(|cell| !cell.is_empty())
        .collect();
    assert_eq!(
        detail_cells,
        ["mechanical_rung_in_flight", "1"],
        "human detail must render the in-flight rung as the VALUE on the field's row: {detail}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_attempts_list_background_renders_engine_snapshot() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let db = engine.db()?;
    let (chore_id, attempt_id) = seed_chore_with_conflict_attempt(&db, &product.id, "Fix the merge conflict", 1300)?;
    let lease_id = format!("cli-bg-lease-{attempt_id}");
    let workspace_id = format!("cli-bg-ws-{attempt_id}");
    db.stamp_conflict_resolution_mechanical_rung(&attempt_id, 1, &lease_id, &workspace_id)?
        .expect("stamp applied");

    let without_flag = run_boss(engine.socket_str(), &["engine", "attempts", "list"])?;
    assert!(
        without_flag.get("background_work").is_none(),
        "flag-absent JSON must omit background_work: {without_flag}"
    );
    let without_text = run_boss_human(engine.socket_str(), &["engine", "attempts", "list"])?;
    assert!(
        !without_text.contains("Background work"),
        "flag-absent human output must not render the snapshot: {without_text}"
    );
    assert!(
        without_text.contains("KIND"),
        "flag-absent human output must still be the history table: {without_text}"
    );

    {
        ladder_lease_registry::register(&CubeWorkspaceLease {
            lease_id: lease_id.clone(),
            workspace_id,
            workspace_path: "/tmp/cli-bg-ws".into(),
            dirty_verified: None,
        });
        let _lease = RegisteredLease(lease_id);

        let listing = run_boss(engine.socket_str(), &["engine", "attempts", "list", "--background"])?;
        let background = listing["background_work"].as_array().expect("background_work");
        assert_eq!(
            background.len(),
            1,
            "CLI must report the engine-provided count, not re-query: {background:?}"
        );
        assert_eq!(background[0]["kind"].as_str(), Some("conflict_remediation"));
        assert_eq!(background[0]["source_id"].as_str(), Some(attempt_id.as_str()));
        assert_eq!(background[0]["phase"].as_str(), Some("Rebasing Fix the merge conflict"));
        assert_eq!(background[0]["work_item_id"].as_str(), Some(chore_id.as_str()));
        let attempts = listing["attempts"].as_array().expect("attempts array");
        assert_eq!(
            attempts.len(),
            1,
            "--background must not hide the history list: {attempts:?}"
        );

        let text = run_boss_human(engine.socket_str(), &["engine", "attempts", "list", "--background"])?;
        assert!(
            text.contains("Background work (1)"),
            "human --background must render the engine-provided count: {text}"
        );
        assert!(
            text.contains("conflict_remediation"),
            "human --background must render the engine-provided kind: {text}"
        );
        assert_eq!(
            table_cell(&text, &attempt_id, "SOURCE ID"),
            attempt_id.as_str(),
            "human --background ID column must be source_id for other engine verbs: {text}"
        );
        assert!(
            !text.contains(&format!("conflict_remediation:{attempt_id}")),
            "human --background must not reprint the namespaced id: {text}"
        );
        assert!(
            text.contains("Rebasing Fix the merge conflict"),
            "human --background must render engine-authored phase text: {text}"
        );
        assert!(
            text.contains("KIND"),
            "human --background must still print the history table: {text}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ledger_work_item_filters_honor_product_and_qualified_selectors() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let first = create_product(&mut client, "First").await?;
    let second = create_product(&mut client, "Second").await?;
    let db = engine.db()?;
    let (first_id, _) = seed_chore_with_ci_attempt(&db, &first.id, "First chore", 800, "fix", "first-head")?;
    let (second_id, second_attempt) =
        seed_chore_with_ci_attempt(&db, &second.id, "Second chore", 801, "fix", "second-head")?;
    let short_id = |id: &str| -> Result<i64> {
        match db.get_work_item(id)? {
            boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => Ok(task.short_id.unwrap()),
            other => anyhow::bail!("expected chore, got {other:?}"),
        }
    };
    let short = short_id(&second_id)?;
    assert_eq!(short_id(&first_id)?, short);
    for selector in [short.to_string(), format!("{}/{short}", second.slug)] {
        for ledger in ["ci", "attempts", "conflicts"] {
            let value = run_boss(
                engine.socket_str(),
                &[
                    "engine",
                    ledger,
                    "list",
                    "--product",
                    &second.slug,
                    "--work-item",
                    &selector,
                ],
            )?;
            let canonical = run_boss(
                engine.socket_str(),
                &[
                    "engine",
                    ledger,
                    "list",
                    "--product",
                    &second.slug,
                    "--work-item",
                    &second_id,
                ],
            )?;
            assert_eq!(value, canonical, "{ledger} {selector}");
            if ledger == "ci" {
                assert_eq!(value["attempts"].as_array().unwrap().len(), 1);
                assert_eq!(value["attempts"][0]["id"], second_attempt);
            }
        }
    }
    for ledger in ["ci", "attempts", "conflicts"] {
        for missing in ["999999", "second/999999", "task_missing", "not-a-selector"] {
            let error = run_boss_expect_failure(
                engine.socket_str(),
                &[
                    "engine",
                    ledger,
                    "list",
                    "--product",
                    &second.slug,
                    "--work-item",
                    missing,
                ],
            )?;
            assert!(
                error.contains("could not resolve") || error.contains("unknown"),
                "{error}"
            );
        }
    }
    Ok(())
}
