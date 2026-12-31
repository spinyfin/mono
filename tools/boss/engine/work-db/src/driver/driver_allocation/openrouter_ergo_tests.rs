//! Behavior tests for the separate OpenRouter Ergo traffic share, worker
//! maximum, overflow, shared weekly budget, DeepSeek 7-day qualification count,
//! and recent per-host throttling stats.

use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product, open_db};
use boss_engine_driver::opencode::openrouter_models::{DEEPSEEK_FLASH_MODEL, ERGO_MODEL};
use boss_protocol::{DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_OPENROUTER, DRIVER_SLUG_OPENROUTER_ERGO};

fn set_task(db: &WorkDb, task_id: &str, col: &str, value: Option<&str>) {
    db.connect()
        .unwrap()
        .execute(
            &format!("UPDATE tasks SET {col} = ?2 WHERE id = ?1"),
            params![task_id, value],
        )
        .unwrap();
}

fn ergo_split(ergo: u8, bedrock: u8, claude: u8) -> DriverTrafficSplit {
    DriverTrafficSplit {
        claude,
        bedrock,
        openrouter_ergo: ergo,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    }
}

fn make_task(db: &WorkDb, product: &str, title: &str, effort: &str, reasoning: &str) -> String {
    let task = create_test_chore_manual(db, product, title);
    set_task(db, &task.id, "effort_level", Some(effort));
    set_task(db, &task.id, "reasoning", Some(reasoning));
    task.id
}

#[test]
fn ergo_share_takes_exactly_bedrock_eligible_work_including_large_and_repair_kinds() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_driver_traffic_split(ergo_split(100, 0, 0)).unwrap();

    // Large coding work is NOT eligible for DeepSeek, but IS eligible for Bedrock & Ergo.
    let large = make_task(&db, &product.id, "large task", "large", "standard");
    assert!(
        !openrouter_eligibility::allows(
            &db.connect().unwrap(),
            &large,
            &ExecutionKind::ChoreImplementation,
            &TaskKind::Chore
        )
        .unwrap()
    );
    let exec = create_ready_chore_execution(&db, &large);
    let decision = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER));
    assert_eq!(decision.model.as_deref(), Some(ERGO_MODEL));
    assert_eq!(decision.reason, REASON_ALLOCATION);

    // CI remediation and conflict resolution are allowed for Bedrock and therefore Ergo.
    for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
        let task = make_task(&db, &product.id, &format!("repair {kind}"), "medium", "standard");
        let decision = decide_execution_driver(&db.connect().unwrap(), &task, kind.clone()).unwrap();
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER), "{kind}");
        assert_eq!(decision.model.as_deref(), Some(ERGO_MODEL), "{kind}");
    }

    // Disabling bedrock_traffic_allocation removes Bedrock only; Ergo keeps working.
    db.set_metadata("bedrock_traffic_allocation", "false").unwrap();
    let still_ergo = make_task(&db, &product.id, "bedrock off", "medium", "standard");
    let decision =
        decide_execution_driver(&db.connect().unwrap(), &still_ergo, ExecutionKind::ChoreImplementation).unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER));
    assert_eq!(decision.model.as_deref(), Some(ERGO_MODEL));

    // Disabling openrouter_response_host_check removes Ergo from automatic routing.
    db.set_metadata(boss_feature_flags::OPENROUTER_RESPONSE_HOST_CHECK_FLAG, "false")
        .unwrap();
    let unchecked = make_task(&db, &product.id, "host check off", "medium", "standard");
    let decision =
        decide_execution_driver(&db.connect().unwrap(), &unchecked, ExecutionKind::ChoreImplementation).unwrap();
    assert_ne!(decision.model.as_deref(), Some(ERGO_MODEL));
}

#[test]
fn ergo_matches_bedrock_for_every_execution_kind_and_task_kind() {
    let registry = boss_engine_driver::DriverRegistry::default();
    let candidates = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER;
    for task_kind in [
        TaskKind::Task,
        TaskKind::Chore,
        TaskKind::Followup,
        TaskKind::ProjectTask,
        TaskKind::Revision,
        TaskKind::Design,
        TaskKind::DesignPostmortem,
        TaskKind::Investigation,
    ] {
        for exec_kind in ExecutionKind::ALL {
            for tier in [false, true] {
                let eligible = eligible_drivers_for_in(&registry, &candidates, &task_kind, &exec_kind, None, tier);
                assert_eq!(
                    eligible.contains(&DRIVER_SLUG_OPENROUTER_ERGO),
                    eligible.contains(&DRIVER_SLUG_BEDROCK),
                    "task_kind={task_kind} exec_kind={exec_kind} tier={tier} eligible={eligible:?}"
                );
            }
        }
    }
}

#[test]
fn moving_bedrock_share_to_ergo_keeps_other_shares_unchanged() {
    let before = DriverTrafficSplit {
        claude: 40,
        codex: 30,
        bedrock: 30,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    let after = DriverTrafficSplit {
        bedrock: 10,
        openrouter_ergo: 20,
        ..before
    };
    after.validate().unwrap();
    assert_eq!(after.claude, before.claude);
    assert_eq!(after.codex, before.codex);
    // Every bucket in [0, 70) stays on codex/claude.
    for bucket in 0..70 {
        assert_eq!(after.driver_for_bucket(bucket), before.driver_for_bucket(bucket));
    }
    // Former bedrock range [70, 100) splits cleanly into bedrock [70, 80) and ergo [80, 100).
    for bucket in 70..80 {
        assert_eq!(after.driver_for_bucket(bucket), DRIVER_SLUG_BEDROCK);
    }
    for bucket in 80..100 {
        assert_eq!(after.driver_for_bucket(bucket), DRIVER_SLUG_OPENROUTER_ERGO);
    }
}

#[test]
fn ergo_and_deepseek_have_separate_worker_maximums_and_ergo_overflows_when_full() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let deepseek_max = db.openrouter_max_workers().unwrap();
    let ergo_max = db.openrouter_ergo_max_workers().unwrap();
    assert_eq!((deepseek_max.max_workers, deepseek_max.upper_bound), (1, 8));
    assert_eq!((ergo_max.max_workers, ergo_max.upper_bound), (2, 8));
    assert!(db.set_openrouter_ergo_max_workers(0).is_err());
    assert!(db.set_openrouter_ergo_max_workers(9).is_err());

    // Fill DeepSeek's 1-worker slot.
    let ds_task = make_task(&db, &product.id, "ds run", "small", "standard");
    set_task(&db, &ds_task, "driver", Some(DRIVER_SLUG_OPENROUTER));
    let ds_exec = create_ready_chore_execution(&db, &ds_task);
    assert!(matches!(
        db.claim_execution_for_dispatch(&ds_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    ));

    // Ergo still has its full 2 slots available and overflows the 3rd to claude.
    db.set_driver_traffic_split(ergo_split(50, 0, 50)).unwrap();
    let mut ergo_execs = Vec::new();
    for i in 0..200 {
        let task = make_task(&db, &product.id, &format!("ergo {i}"), "medium", "standard");
        let exec = create_ready_chore_execution(&db, &task);
        let decision = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
        if decision.driver.as_deref() == Some(DRIVER_SLUG_OPENROUTER) && decision.model.as_deref() == Some(ERGO_MODEL) {
            ergo_execs.push(exec);
            if ergo_execs.len() == 3 {
                break;
            }
        }
    }
    assert_eq!(ergo_execs.len(), 3, "expected 3 Ergo-allocated executions");
    assert!(matches!(
        db.claim_execution_for_dispatch(&ergo_execs[0].id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert!(matches!(
        db.claim_execution_for_dispatch(&ergo_execs[1].id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let occupancies = crate::openrouter_concurrency::model_occupancies(&db.connect().unwrap(), None).unwrap();
    assert_eq!(occupancies, (1, 2));

    // Third Ergo execution overflows onto Claude instead of waiting.
    assert!(matches!(
        db.claim_execution_for_dispatch(&ergo_execs[2].id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let overflow = db.get_execution_driver_decision(&ergo_execs[2].id).unwrap().unwrap();
    assert_eq!(overflow.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    assert_eq!(overflow.reason, REASON_ALLOCATION_OVERFLOW);
    assert_eq!(overflow.model, None);
}

#[test]
fn shared_weekly_budget_routes_ergo_to_other_drivers_when_exhausted() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_driver_traffic_split(ergo_split(50, 0, 50)).unwrap();
    db.set_metadata(crate::METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD, "0")
        .unwrap();

    for i in 0..20 {
        let task = make_task(&db, &product.id, &format!("budgeted {i}"), "medium", "standard");
        let exec = create_ready_chore_execution(&db, &task);
        let decision = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
        assert_eq!(decision.reason, REASON_ALLOCATION);
    }
}

#[test]
fn availability_reports_per_model_spend_qualification_and_host_throttling() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    // One qualifying small chore and one non-qualifying revision whose root is medium.
    let small = make_task(&db, &product.id, "small", "small", "standard");
    let _ = create_ready_chore_execution(&db, &small);
    let root = make_task(&db, &product.id, "medium root", "medium", "standard");
    let rev = make_task(&db, &product.id, "small rev", "small", "standard");
    set_task(&db, &rev, "kind", Some("revision"));
    set_task(&db, &rev, "parent_task_id", Some(&root));
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(rev)
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap();

    // Record one DeepSeek run and one Ergo run with throttling stats.
    let conn = db.connect().unwrap();
    for (id, model, host, requests, throttled, cost_nanos) in [
        ("ds", DEEPSEEK_FLASH_MODEL, "Morph", 10i64, 1i64, 2_000_000_000i64),
        ("ergo", ERGO_MODEL, "Reka", 20i64, 5i64, 4_000_000_000i64),
    ] {
        let exec_id = format!("{id}-exec");
        let run_id = format!("{id}-run");
        conn.execute(
            "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver, model)
             VALUES (?1, ?2, 'chore_implementation', 'completed', 'repo', ?3, ?4, ?5)",
            params![
                exec_id,
                format!("item-{id}"),
                now.to_string(),
                DRIVER_SLUG_OPENROUTER,
                model
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at, finished_at, model)
             VALUES (?1, ?2, 'agent', 'completed', ?3, ?3, ?3, ?4)",
            params![run_id, exec_id, now.to_string(), model],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_provider_requests(
                 run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
                 prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens, reported_cost_nanos
             ) VALUES (?1, 'openrouter', ?2, ?3, ?4, ?4, 0, 0, 0, 0, 0, ?5)",
            params![run_id, host, requests, throttled, cost_nanos],
        )
        .unwrap();
    }
    drop(conn);

    let availability = db.driver_availability().unwrap();
    let routing = availability.routing();
    let qual = routing.openrouter_deepseek_qualification.unwrap();
    assert_eq!(qual.window_days, 7);
    assert_eq!(qual.qualified_launches, 1);
    assert_eq!(qual.total_launches, 2);

    let budget = routing.openrouter_budget.unwrap();
    assert_eq!(budget.spent_microusd, Some(6_000_000));
    let ds_spend = budget
        .by_model
        .iter()
        .find(|m| m.model == DEEPSEEK_FLASH_MODEL)
        .unwrap();
    let ergo_spend = budget.by_model.iter().find(|m| m.model == ERGO_MODEL).unwrap();
    assert_eq!(ds_spend.spent_microusd, 2_000_000);
    assert_eq!(ergo_spend.spent_microusd, 4_000_000);

    // Worst throttled host (Reka: 5) appears first.
    assert_eq!(routing.openrouter_host_throttling.len(), 2);
    assert_eq!(routing.openrouter_host_throttling[0].serving_provider, "Reka");
    assert_eq!(routing.openrouter_host_throttling[0].throttled, 5);
    assert_eq!(routing.openrouter_host_throttling[0].requests, 20);
    assert_eq!(routing.openrouter_host_throttling[1].serving_provider, "Morph");
    assert_eq!(routing.openrouter_host_throttling[1].throttled, 1);
}
