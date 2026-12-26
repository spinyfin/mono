//! Tests for driver traffic allocation.
//!
//! The end-to-end cases deliberately go through `create_ready_chore_execution`
//! (which funnels into `insert_execution`) rather than calling
//! `decide_execution_driver` directly, so they exercise the same path real
//! insertion takes: decide, persist, read back. `launch_tests` covers
//! revalidation when a queued execution is claimed or launched.

use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_product, create_test_product_named, open_db,
};
use boss_protocol::{
    CreateExecutionInput, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    ExecutionStatus, WorkItemPatch,
};

/// Rewrite a work item's `kind` in place.
///
/// Allocation reads `tasks.kind` to ask the capability gate what a row of
/// that kind needs, so covering every [`TaskKind`] means having a row of
/// every kind. Writing the column directly (rather than reaching for a
/// per-kind constructor, several of which need a parent/project/doc pointer
/// this test does not care about) keeps the sweep exhaustive over
/// `TaskKind::ALL` — a new variant is covered the day it is added.
fn set_task_kind(db: &WorkDb, work_item_id: &str, kind: &TaskKind) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET kind = ?1 WHERE id = ?2",
        params![kind.as_str(), work_item_id],
    )
    .unwrap();
}

fn create_test_automation(db: &WorkDb, product_id: &str) -> boss_protocol::Automation {
    db.create_automation(boss_protocol::CreateAutomationInput {
        product_id: product_id.to_owned(),
        name: "Fix clippy".to_owned(),
        repo_remote_url: None,
        trigger: boss_protocol::AutomationTrigger::Schedule {
            cron: "0 14 * * 1-5".to_owned(),
            timezone: "America/Los_Angeles".to_owned(),
        },
        standing_instruction: "Fix any new clippy warnings.".to_owned(),
        open_task_limit: 1,
        catch_up_window_secs: None,
        enabled: true,
        created_via: None,
    })
    .unwrap()
}

/// Every driver an eligible row was allocated to across `count` fresh chores.
pub(super) fn allocated_drivers(db: &WorkDb, product_id: &str, count: usize) -> Vec<Option<String>> {
    (0..count)
        .map(|i| {
            let chore = create_test_chore(db, product_id, format!("chore {i}"));
            let execution = create_ready_chore_execution(db, &chore.id);
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(decision.reason, REASON_ALLOCATION, "eligible row must be allocated");
            decision.driver
        })
        .collect()
}

#[test]
fn hash_bucket_is_stable_across_calls() {
    let id = "task_abc123";
    assert_eq!(hash_bucket(id), hash_bucket(id));
}

#[test]
fn hash_bucket_is_in_range() {
    for id in ["task_a", "task_b", "task_c", "exec_zzz", ""] {
        assert!(hash_bucket(id) < 100, "bucket out of range for {id:?}");
    }
}

/// The shipped default is behaviour-preserving: never configured means
/// everything allocates to the engine default driver, and `grok` — whose
/// spawn path is currently broken — gets nothing.
#[test]
fn split_defaults_to_all_claude_and_persists_across_get() {
    let (_dir, db) = open_db();
    let default = db.get_driver_traffic_split().unwrap();
    assert_eq!(default, DriverTrafficSplit::new(0, 100, 0, 0));
    assert_eq!(default.grok, 0, "grok must ship at 0");
    assert_eq!(default.agy, 0, "agy must ship at 0");
    assert_eq!(default.agy_3p, 0, "agy-3p must ship at 0");
    assert_eq!(
        boss_engine_effort::ENGINE_DEFAULT_DRIVER,
        DRIVER_SLUG_CLAUDE,
        "the default split's 100% driver must be the engine default, or the default is not behaviour-preserving",
    );

    let split = DriverTrafficSplit::new(20, 30, 30, 20);
    assert_eq!(db.set_driver_traffic_split(split).unwrap(), split);
    assert_eq!(db.get_driver_traffic_split().unwrap(), split);
}

/// An invalid split is refused outright — not clamped, redistributed, or
/// normalised — and leaves the persisted value untouched.
#[test]
fn set_rejects_splits_that_do_not_sum_to_one_hundred() {
    let (_dir, db) = open_db();
    let good = DriverTrafficSplit::new(10, 60, 30, 0);
    db.set_driver_traffic_split(good).unwrap();

    for bad in [
        DriverTrafficSplit::new(0, 0, 0, 0),
        DriverTrafficSplit::new(50, 50, 50, 0),
        DriverTrafficSplit::new(10, 60, 10, 0),
        DriverTrafficSplit::new(0, 99, 0, 0),
        DriverTrafficSplit::new(0, 100, 0, 1),
    ] {
        let err = db.set_driver_traffic_split(bad).unwrap_err();
        assert!(err.to_string().contains("sum to exactly 100"), "{err}");
        assert_eq!(
            db.get_driver_traffic_split().unwrap(),
            good,
            "a rejected split must not have been written",
        );
    }
}

/// Invalid persisted data cannot silently revive a disabled default driver.
#[test]
fn unparseable_or_invalid_persisted_split_fails_loudly() {
    for raw in [
        r#"{"grok":50,"claude":50,"codex":50,"agy":0}"#,
        "not json",
        r#"{"grok":0}"#,
    ] {
        let (_dir, db) = open_db();
        db.set_metadata(METADATA_KEY_DRIVER_TRAFFIC_SPLIT, raw).unwrap();
        assert!(
            db.get_driver_traffic_split()
                .unwrap_err()
                .to_string()
                .contains("persisted split"),
            "raw {raw:?}"
        );
    }
}

/// Code-level eligibility is the dispatch capability gate ∩
/// `launch_implemented()`. A 0% share is applied by the bucket line after
/// the current split is read. Asserted against `check_dispatch`
/// for every kind, so a `KindRequirements` or `CapabilitySet` change moves
/// both together or fails here.
///
/// Exercised at `ChoreImplementation` — the execution kind every real
/// allocation site in this file's other tests actually produces
/// (`create_ready_chore_execution`) — since it carries no
/// `ExecutionKind`-level escalation of its own; the escalated kinds
/// (`ConflictResolution` / `CiRemediation`) are covered separately by
/// `conflict_resolution_and_ci_remediation_are_never_allocated`.
#[test]
fn eligibility_requires_the_capability_gate_and_launch_implemented() {
    let registry = boss_engine_driver::DriverRegistry::default();
    let execution_kind = ExecutionKind::ChoreImplementation;
    for kind in TaskKind::ALL {
        let eligible = eligible_drivers_for(kind, &execution_kind, None, false);
        for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            // A split may precede a driver's registration. That driver must
            // fail closed until the registry can apply its capability gate.
            let gate_ok = registry
                .resolver(driver)
                .is_some_and(|resolver| resolver.check_dispatch(kind, Some(&execution_kind)).is_ok());
            assert_eq!(
                eligible.contains(&driver),
                gate_ok && registry.get(driver).is_some_and(|driver| driver.launch_implemented()),
                "{driver} eligibility for {kind} must require the capability gate and launch_implemented()",
            );
        }
    }
}

#[test]
fn unpinned_model_overrides_exclude_hosted_alternatives() {
    let registry = boss_engine_driver::DriverRegistry::default();
    let eligible = |model| {
        eligible_drivers_for_in(
            &registry,
            &[
                DRIVER_SLUG_AGY_3P,
                DRIVER_SLUG_CLAUDE,
                DRIVER_SLUG_CODEX,
                DRIVER_SLUG_AGY,
            ],
            &TaskKind::Chore,
            &ExecutionKind::ChoreImplementation,
            model,
            false,
        )
    };
    assert!(eligible(None).contains(&"agy-3p"));
    for model in ["opus", "sonnet", "claude-opus-5-5-high"] {
        assert_eq!(eligible(Some(model)), vec!["claude"], "{model}");
    }
    assert!(eligible(Some("unknown-model")).is_empty());
    assert_eq!(eligible(Some("gpt-6-astra")), vec!["codex"]);
}

/// The hard invariant, end to end and across every work-item kind: whatever
/// driver a row is allocated to, the dispatch capability gate accepts that
/// `(kind, driver)` pair — so allocation can never strand a row on a driver
/// that refuses it at spawn.
///
/// This is also the widening this change is about: `design`,
/// `investigation`, `design_postmortem` and friends are allocated now,
/// where the previous hardcoded slice left them on the default driver.
#[test]
fn every_kind_is_allocated_to_a_driver_the_gate_accepts() {
    let registry = boss_engine_driver::DriverRegistry::default();
    for split in [
        DriverTrafficSplit::new(0, 100, 0, 0),
        DriverTrafficSplit::new(33, 33, 34, 0),
        DriverTrafficSplit::new(10, 60, 30, 0),
        DriverTrafficSplit::new(0, 0, 100, 0),
        DriverTrafficSplit::new(10, 20, 30, 40),
    ] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(split).unwrap();
        let product = create_test_product(&db);
        for kind in TaskKind::ALL {
            for i in 0..12 {
                let chore = create_test_chore(&db, &product.id, format!("{kind} row {i}"));
                set_task_kind(&db, &chore.id, kind);
                let execution = create_ready_chore_execution(&db, &chore.id);
                let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
                assert_eq!(decision.reason, REASON_ALLOCATION, "{kind} row must be allocated");
                let driver = decision.driver.expect("an allocated row always names a driver");
                registry
                    .resolver(&driver)
                    .expect("allocation must only ever name a registered driver")
                    .check_dispatch(kind, Some(&ExecutionKind::ChoreImplementation))
                    .unwrap_or_else(|e| {
                        panic!("allocated {driver} for {kind} under {split:?}, but the gate refuses it: {e}")
                    });
            }
        }
    }
}

/// The dedicated design/investigation tier restricts allocation to drivers
/// with a tier model (Claude, Codex, and Antigravity) before the existing
/// traffic split is applied. A postmortem retains ordinary allocation because
/// its distinct task kind is the carve-out.
#[test]
fn design_and_investigation_never_allocate_to_grok_but_postmortems_remain_ordinary() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(70, 10, 10, 10))
        .unwrap();
    let product = create_test_product(&db);

    let mut saw_design_agy = false;
    let mut saw_investigation_agy = false;
    for index in 0..200 {
        let design = create_test_chore(&db, &product.id, format!("design {index}"));
        set_task_kind(&db, &design.id, &TaskKind::Design);
        let investigation = create_test_chore(&db, &product.id, format!("investigation {index}"));
        db.update_work_item(
            &investigation.id,
            WorkItemPatch {
                reasoning: Some("investigation".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        for (chore, saw_agy) in [
            (&design, &mut saw_design_agy),
            (&investigation, &mut saw_investigation_agy),
        ] {
            let execution = create_ready_chore_execution(&db, &chore.id);
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert!(
                decision.driver.as_deref().is_some_and(|driver| {
                    driver == DRIVER_SLUG_CLAUDE || driver == DRIVER_SLUG_CODEX || driver == DRIVER_SLUG_AGY
                }),
                "{} allocated {:?}",
                chore.name,
                decision.driver,
            );
            *saw_agy |= decision.driver.as_deref() == Some(DRIVER_SLUG_AGY);
        }
    }
    assert!(saw_design_agy, "design rows must be eligible for agy allocation");
    assert!(
        saw_investigation_agy,
        "investigation rows must be eligible for agy allocation"
    );

    let postmortem = create_test_chore(&db, &product.id, "postmortem ordinary allocation");
    set_task_kind(&db, &postmortem.id, &TaskKind::DesignPostmortem);
    let mut saw_grok = false;
    for index in 0..200 {
        let chore = if index == 0 {
            postmortem.clone()
        } else {
            create_test_chore(&db, &product.id, format!("postmortem {index}"))
        };
        set_task_kind(&db, &chore.id, &TaskKind::DesignPostmortem);
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        saw_grok |= decision.driver.as_deref() == Some(DRIVER_SLUG_GROK);
    }
    assert!(
        saw_grok,
        "ordinary postmortem allocation must retain Grok's configured share"
    );
}

/// A PR review dispatches on the review pool's pinned driver, not on the
/// row's — so its decision must record that actual driver and the pool
/// override, never a row pin. Deliberate: the pool pin is what keeps who
/// authored a change from deciding who reviews it
/// (`coordinator::pool_dispatch_policy_for_worker_id`).
#[test]
fn pr_review_executions_record_the_pool_driver_over_a_row_pin() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "reviewed chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some(DRIVER_SLUG_CODEX.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    let decision = db.get_execution_driver_decision(&review.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    assert_eq!(decision.reason, REASON_POOL);
    assert_eq!(
        db.get_execution_driver_slug(&review.id).unwrap().as_deref(),
        decision.driver.as_deref(),
        "the persisted review decision must name the driver dispatch uses",
    );

    // The implementation execution for the same row still honours its pin —
    // it is the review that is pool-pinned, not the work item.
    let implementation = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&implementation.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_EXPLICIT);
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CODEX));
}

/// Conflict resolution and CI remediation require command outcomes. Claude
/// remains the only funded eligible driver with either Bedrock harness.
#[test]
fn conflict_resolution_and_ci_remediation_stay_on_claude_regardless_of_the_split() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        let (_dir, db) = open_db();
        // grok=50, claude=30, codex=20 — claude is a minority share, so this
        // proves the restriction is the capability gate, not a split that
        // happens to favour claude.
        db.set_driver_traffic_split(DriverTrafficSplit::new(50, 30, 20, 0))
            .unwrap();
        let product = create_test_product(&db);
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            let chore = create_test_chore(&db, &product.id, format!("{kind} chore"));
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(
                decision.reason,
                if opencode { REASON_ALLOCATION } else { REASON_CAPABILITY },
                "{kind} must record the capability constraint independently of shares",
            );
            assert_eq!(
                decision.driver.as_deref(),
                Some(DRIVER_SLUG_CLAUDE),
                "{kind} must be capability-gated to claude even though claude is the minority share",
            );
        }
    }
}

/// A funded `agy-3p` share cannot take conflict resolution or CI remediation:
/// the harness lacks CommandOutcomeObservation, and Bedrock has zero share.
#[test]
fn conflict_resolution_and_ci_remediation_stay_on_claude_when_agy_3p_is_funded() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(DriverTrafficSplit::with_agy_3p(0, 30, 0, 0, 70))
            .unwrap();
        let product = create_test_product(&db);
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            let chore = create_test_chore(&db, &product.id, format!("{kind} agy-3p share"));
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(
                decision.reason,
                if opencode { REASON_ALLOCATION } else { REASON_CAPABILITY }
            );
            assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
        }
    }
}

/// A live `tasks.driver = agy-3p` pin must yield for ConflictResolution /
/// CiRemediation rather than record an explicit decision the spawn path
/// would then hard-fail on.
#[test]
fn conflict_resolution_and_ci_remediation_yield_an_agy_3p_task_pin_to_claude() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(DriverTrafficSplit::with_agy_3p(0, 20, 0, 0, 80))
            .unwrap();
        let product = create_test_product(&db);
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            let chore = create_test_chore(&db, &product.id, format!("{kind} agy-3p pinned"));
            db.update_work_item(
                &chore.id,
                WorkItemPatch {
                    driver: Some(DRIVER_SLUG_AGY_3P.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(
                decision.reason,
                if opencode { REASON_ALLOCATION } else { REASON_CAPABILITY }
            );
            assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
            assert_eq!(
                db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
                Some(DRIVER_SLUG_CLAUDE),
            );
        }
    }
}

/// A live `tasks.driver = codex` pin must yield for ConflictResolution /
/// CiRemediation rather than record an explicit codex decision the spawn
/// path would then hard-fail on. Allocation places the row among the
/// eligible set instead, respecting the live Bedrock capability switch.
#[test]
fn conflict_resolution_and_ci_remediation_yield_a_codex_task_pin_to_claude() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        let (_dir, db) = open_db();
        // Claude is a minority share so the result cannot be explained by the
        // split alone: the capability gate must reject Codex. Bedrock is
        // eligible with opencode enabled, but its zero share keeps it off.
        db.set_driver_traffic_split(DriverTrafficSplit::new(10, 20, 70, 0))
            .unwrap();
        let product = create_test_product(&db);
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            let chore = create_test_chore(&db, &product.id, format!("{kind} pinned chore"));
            db.update_work_item(
                &chore.id,
                WorkItemPatch {
                    driver: Some(DRIVER_SLUG_CODEX.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(
                decision.reason,
                if opencode { REASON_ALLOCATION } else { REASON_CAPABILITY },
                "{kind}: codex pin must yield to allocation among eligible drivers, not record explicit",
            );
            assert_eq!(
                decision.driver.as_deref(),
                Some(DRIVER_SLUG_CLAUDE),
                "{kind}: yielded pin must allocate to claude",
            );
            // Spawn-time / events-socket resolver must also refuse to honour the
            // live pin for this execution kind.
            assert_eq!(
                db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
                Some(DRIVER_SLUG_CLAUDE),
                "{kind}: live codex pin must not win at lookup once the gate refuses it",
            );
        }
    }
}

/// Same pin-yield as the task pin, but via `products.default_driver` — the
/// documented way to run a whole product on a non-default driver.
#[test]
fn conflict_resolution_and_ci_remediation_yield_a_codex_product_pin_to_claude() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(DriverTrafficSplit::new(10, 20, 70, 0))
            .unwrap();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some(DRIVER_SLUG_CODEX.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            let chore = create_test_chore(&db, &product.id, format!("{kind} product-pin chore"));
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(
                decision.reason,
                if opencode { REASON_ALLOCATION } else { REASON_CAPABILITY },
                "{kind}: product codex pin must yield to allocation, not record explicit",
            );
            assert_eq!(
                decision.driver.as_deref(),
                Some(DRIVER_SLUG_CLAUDE),
                "{kind}: yielded product pin must allocate to claude",
            );
            assert_eq!(
                db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
                Some(DRIVER_SLUG_CLAUDE),
                "{kind}: live product pin must not win at lookup once the gate refuses it",
            );
        }
    }
}

/// An ordinary chore implementation with a codex pin still honours the pin
/// — the yield is execution-kind-specific, not a general pin disable.
#[test]
fn ordinary_chore_implementation_still_honours_a_codex_task_pin() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "pinned ordinary chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some(DRIVER_SLUG_CODEX.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_EXPLICIT);
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CODEX));
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
    );
}

/// Work that came from an automation prefers the automation pool, but may
/// spill to an ordinary worker. Its durable decision therefore remains the
/// row's own driver decision; the lookup uses the claimed worker slot to
/// select the home-pool override only when it actually landed there.
#[test]
fn automation_sourced_rows_record_their_own_driver_decision() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "automation-sourced chore");
    let automation = db
        .create_automation(boss_protocol::CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Fix clippy".to_owned(),
            repo_remote_url: None,
            trigger: boss_protocol::AutomationTrigger::Schedule {
                cron: "0 14 * * 1-5".to_owned(),
                timezone: "America/Los_Angeles".to_owned(),
            },
            standing_instruction: "Fix any new clippy warnings.".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET source_automation_id = ?1 WHERE id = ?2",
        params![&automation.id, &chore.id],
    )
    .unwrap();
    drop(conn);

    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CODEX));
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "before a slot is claimed, automation provenance does not pretend \
         the execution has already landed on the automation pool",
    );
}

/// A live `tasks.driver = codex` pin still wins the durable decision for an
/// automation-sourced row. A claimed `auto-worker-N` slot has no pool
/// dispatch policy, so lookup keeps the row's own driver.
#[test]
fn automation_sourced_rows_keep_row_driver_when_claimed_by_automation_worker() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "automation-sourced pinned chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some(DRIVER_SLUG_CODEX.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let automation = db
        .create_automation(boss_protocol::CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Fix clippy".to_owned(),
            repo_remote_url: None,
            trigger: boss_protocol::AutomationTrigger::Schedule {
                cron: "0 14 * * 1-5".to_owned(),
                timezone: "America/Los_Angeles".to_owned(),
            },
            standing_instruction: "Fix any new clippy warnings.".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET source_automation_id = ?1 WHERE id = ?2",
        params![&automation.id, &chore.id],
    )
    .unwrap();
    drop(conn);

    let execution = create_ready_chore_execution(&db, &chore.id);
    db.create_run(CreateRunInput {
        execution_id: execution.id.clone(),
        agent_id: "auto-worker-1".to_owned(),
        status: Some("active".to_owned()),
        error_text: None,
        result_summary: None,
        transcript_path: None,
        artifacts_path: None,
        started_at: None,
        finished_at: None,
    })
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "an automation-pool slot does not override the row's own driver",
    );
}

#[test]
fn automation_sourced_rows_use_live_pin_when_spilled_to_ordinary_worker() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "spilled automation chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some(DRIVER_SLUG_CODEX.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let automation = db
        .create_automation(boss_protocol::CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Fix clippy".to_owned(),
            repo_remote_url: None,
            trigger: boss_protocol::AutomationTrigger::Schedule {
                cron: "0 14 * * 1-5".to_owned(),
                timezone: "America/Los_Angeles".to_owned(),
            },
            standing_instruction: "Fix any new clippy warnings.".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET source_automation_id = ?1 WHERE id = ?2",
        params![&automation.id, &chore.id],
    )
    .unwrap();
    drop(conn);

    let execution = create_ready_chore_execution(&db, &chore.id);
    db.create_run(CreateRunInput {
        execution_id: execution.id.clone(),
        agent_id: "worker-1".to_owned(),
        status: Some("active".to_owned()),
        error_text: None,
        result_summary: None,
        transcript_path: None,
        artifacts_path: None,
        started_at: None,
        finished_at: None,
    })
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "a spilled automation execution must resolve like compose_worker_spawn for worker-N",
    );
}

/// Automation triage has no tasks row and is not pool-pinned. The traffic
/// split allocates it like other unpinned work; a PR review on the same
/// split still records the review pool's Claude pin.
#[test]
fn automation_triage_is_allocated_from_the_traffic_split() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let automation = create_test_automation(&db, &product.id);
    let triage = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();
    let decision = db.get_execution_driver_decision(&triage.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CODEX));
    assert_eq!(
        db.get_execution_driver_slug(&triage.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "unclaimed triage lookup uses the driver stamped at insert",
    );

    let chore = create_test_chore(&db, &product.id, "reviewed chore");
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let review_decision = db.get_execution_driver_decision(&review.id).unwrap().unwrap();
    assert_eq!(review_decision.reason, REASON_POOL);
    assert_eq!(review_decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
}

/// A claimed `auto-worker-N` slot must not relabel a triage run as Claude.
/// Lookup uses the driver stamped from traffic allocation.
#[test]
fn automation_triage_lookup_uses_allocated_driver_on_an_automation_pool_slot() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let automation = create_test_automation(&db, &product.id);
    let triage = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();
    db.create_run(CreateRunInput {
        execution_id: triage.id.clone(),
        agent_id: "auto-worker-1".to_owned(),
        status: Some("active".to_owned()),
        error_text: None,
        result_summary: None,
        transcript_path: None,
        artifacts_path: None,
        started_at: None,
        finished_at: None,
    })
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&triage.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "a claimed automation-pool slot must not override triage's allocated driver",
    );
}

/// When Claude is quota-exhausted, triage follows ordinary allocated work
/// onto remaining funded drivers instead of waiting for Claude. Exhausting
/// every funded driver parks it with the same wait as ordinary work.
#[test]
fn automation_triage_reroutes_when_its_driver_is_quota_exhausted() {
    use crate::driver_exhaustion_tests::{now, quota};

    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 50, 0))
        .unwrap();
    let product = create_test_product(&db);
    let reset = now() + 3600;
    db.record_driver_exhaustion("claude", "other", &quota(Some(reset)), now())
        .unwrap();

    let automation = create_test_automation(&db, &product.id);
    let triage = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();
    let decision = db.get_execution_driver_decision(&triage.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_eq!(
        decision.driver.as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "triage must leave an exhausted Claude share for remaining funded drivers",
    );
    assert_eq!(db.get_execution(&triage.id).unwrap().dispatch_wait_reason, None);

    db.record_driver_exhaustion("codex", "other", &quota(Some(reset)), now())
        .unwrap();
    let waiting_automation = create_test_automation(&db, &product.id);
    let waiting = db
        .create_automation_triage_execution(&waiting_automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();
    let wait_decision = db.get_execution_driver_decision(&waiting.id).unwrap().unwrap();
    assert_eq!(wait_decision.reason, REASON_ALLOCATION_WAIT);
    let parked = db.get_execution(&waiting.id).unwrap();
    assert_eq!(parked.status, ExecutionStatus::Ready);
    assert!(
        parked
            .dispatch_wait_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("quota")),
        "triage must wait like ordinary work when every funded driver is exhausted, got {:?}",
        parked.dispatch_wait_reason,
    );
}

/// A restricted eligible set holding no share at all is a loud failure, not
/// a quiet fallback to the engine default: zero means zero, and the default
/// driver may be exactly the one the kind refuses. Exercised through
/// `allocate_among` to isolate the zero-share error from the capability gate.
#[test]
fn allocation_fails_loudly_when_no_eligible_driver_holds_a_share() {
    let split = DriverTrafficSplit::new(0, 100, 0, 0);
    let err = allocate_among(split, "task_zero", &TaskKind::Design, &[DRIVER_SLUG_GROK]).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("task_zero"), "{text}");
    assert!(text.contains("design"), "{text}");
    assert!(text.contains("0 share"), "{text}");
    assert!(
        !text.contains(DRIVER_SLUG_CLAUDE) || text.contains("claude=100"),
        "the error must not read as a fallback to claude: {text}",
    );
}

#[test]
fn design_tier_fails_when_only_grok_is_funded() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
        .unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "design tier fallback");
    set_task_kind(&db, &task.id, &TaskKind::Design);

    let err = decide_execution_driver(&db.connect().unwrap(), &task.id, ExecutionKind::TaskImplementation).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("0 share"), "{text}");
    for eligible_driver in [DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_AGY] {
        assert!(
            text.contains(&format!("{eligible_driver} excluded: 0% share")),
            "design-tier refusal must name eligible 0% driver {eligible_driver}: {text}",
        );
    }
    assert!(
        !text.contains(&format!("{DRIVER_SLUG_GROK} excluded: 0% share")),
        "design-tier refusal must not attach 0% exclusions for ineligible driver {DRIVER_SLUG_GROK}: {text}",
    );
    let exclusions =
        DriverTrafficSplit::new(0, 100, 0, 0).zero_share_exclusions_among(&[DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE]);
    assert_eq!(exclusions, vec!["codex excluded: 0% share".to_owned()]);
    assert!(!text.ends_with("; "), "{text}");
}

#[test]
fn design_tier_allocates_to_agy_when_only_grok_and_agy_are_funded() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(50, 0, 0, 50))
        .unwrap();
    let product = create_test_product(&db);
    for index in 0..20 {
        let task = create_test_chore(&db, &product.id, format!("design agy only {index}"));
        set_task_kind(&db, &task.id, &TaskKind::Design);
        let execution = create_ready_chore_execution(&db, &task.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_AGY));
        assert_eq!(decision.reason, REASON_ALLOCATION);
    }
}

#[test]
fn design_row_allocated_to_agy_resolves_to_carbon_with_effort_clamped_at_high() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let product = create_test_product(&db);

    for (effort, expected_model) in [
        (EffortLevel::Trivial, "gemini-4-carbon-low"),
        (EffortLevel::Small, "gemini-4-carbon-medium"),
        (EffortLevel::Medium, "gemini-4-carbon-high"),
        (EffortLevel::Large, "gemini-4-carbon-high"),
        (EffortLevel::Max, "gemini-4-carbon-high"),
    ] {
        let design = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("design {effort:?}"))
                    .effort_level(effort)
                    .build(),
            )
            .unwrap();
        set_task_kind(&db, &design.id, &TaskKind::Design);
        let execution = create_ready_chore_execution(&db, &design.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_AGY));
        assert_eq!(decision.reason, REASON_ALLOCATION);

        let config = boss_engine_effort::resolve_spawn_config(
            &boss_engine_effort::SpawnResolutionInput::builder()
                .allocated_driver(decision.driver.as_deref().unwrap())
                .kind(&TaskKind::Design)
                .effort_level(effort)
                .build(),
        )
        .unwrap();
        assert_eq!(config.driver, DRIVER_SLUG_AGY);
        assert_eq!(config.model, expected_model, "effort={effort:?}");
    }
}

/// An empty eligible set is an error too, never the engine default.
#[test]
fn allocation_fails_loudly_when_nothing_is_eligible() {
    let err = allocate_among(DriverTrafficSplit::default(), "task_none", &TaskKind::Chore, &[]).unwrap_err();
    assert!(err.to_string().contains("no driver is eligible"), "{err}");
}

#[test]
fn allocation_renormalises_four_shares_and_never_revives_zero_agy() {
    let eligible = [DRIVER_SLUG_CODEX, DRIVER_SLUG_AGY];
    let split = DriverTrafficSplit::new(10, 20, 30, 40);
    let zero_agy = DriverTrafficSplit::new(10, 60, 30, 0);
    let mut saw_agy = false;
    for i in 0..200 {
        let id = format!("task_{i}");
        let driver = allocate_among(split, &id, &TaskKind::Chore, &eligible).unwrap();
        let expected = if hash_bucket(&id) < 42 {
            DRIVER_SLUG_CODEX
        } else {
            DRIVER_SLUG_AGY
        };
        assert_eq!(driver, expected);
        saw_agy |= driver == DRIVER_SLUG_AGY;
        assert_eq!(
            allocate_among(zero_agy, &id, &TaskKind::Chore, &eligible).unwrap(),
            DRIVER_SLUG_CODEX
        );
    }
    assert!(saw_agy);
    let err = allocate_among(zero_agy, "task_zero_agy", &TaskKind::Chore, &[DRIVER_SLUG_AGY]).unwrap_err();
    assert!(err.to_string().contains("agy=0"));
}

/// A driver at 0% receives no allocated rows; the other shares still land.
#[test]
fn zero_agy_share_receives_no_allocated_rows() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(10, 20, 70, 0))
        .unwrap();
    let product = create_test_product(&db);
    let drivers = allocated_drivers(&db, &product.id, 200);
    for slug in &drivers {
        assert!(matches!(slug.as_deref(), Some("claude" | "codex" | "grok")));
    }
    for expected in ["claude", "codex", "grok"] {
        assert!(drivers.iter().any(|slug| slug.as_deref() == Some(expected)));
    }
}

/// The only capable drivers must remain dispatchable even at zero share:
/// with opencode live, Claude and Bedrock are both capable, so when both
/// are at 0% the deterministic capability fallback keeps the work dispatchable.
#[test]
fn conflict_resolution_and_ci_remediation_use_capability_pin_when_claude_is_at_zero() {
    for split in [
        DriverTrafficSplit::new(0, 0, 90, 10),
        DriverTrafficSplit::new(0, 0, 100, 0),
        DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100),
        DriverTrafficSplit::with_agy_3p(0, 0, 50, 0, 50),
    ] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(split).unwrap();
        let product = create_test_product(&db);
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            let chore = create_test_chore(&db, &product.id, format!("{kind} under {split:?}"));
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(decision.reason, REASON_CAPABILITY);
            assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
            assert_eq!(decision.split_at_decision, None, "capability pins do not use shares");
            assert_eq!(db.get_execution_driver_slug(&execution.id).unwrap(), decision.driver);
            assert_eq!(
                db.claim_execution_for_dispatch(&execution.id).unwrap(),
                DispatchClaimOutcome::Won,
                "{kind} under {split:?} must remain dispatchable",
            );
            assert_eq!(
                db.refresh_execution_driver_decision(&execution.id).unwrap(),
                Some(decision)
            );
        }
    }
}

#[test]
fn unavailable_driver_shares_never_enable_zero_share_candidates() {
    let agy_partial = DriverTrafficSplit::new(0, 0, 90, 10);
    let agy_all = DriverTrafficSplit::new(0, 0, 0, 100);
    let no_agy = DriverTrafficSplit::new(0, 0, 100, 0);

    assert!(
        allocate_among(agy_partial, "task_partial", &TaskKind::Chore, &[DRIVER_SLUG_CLAUDE]).is_err(),
        "a leftover agy share with funded registered drivers is not the whole-share fallback",
    );
    assert!(
        allocate_among(agy_partial, "task_empty", &TaskKind::Chore, &[]).is_err(),
        "an empty eligible set is NoEligibleDriver, not a fallback",
    );
    assert!(
        allocate_among(agy_all, "task_empty", &TaskKind::Chore, &[]).is_err(),
        "agy = 100 must not convert an empty eligible set into default routing",
    );
    assert!(
        allocate_among(agy_all, "task_unavailable", &TaskKind::Chore, &[DRIVER_SLUG_CLAUDE]).is_err(),
        "agy cannot launch, and the default driver has no share",
    );
    assert!(allocate_among(no_agy, "task_zero", &TaskKind::Chore, &[DRIVER_SLUG_CLAUDE]).is_err());
}

/// agy at 0% is unreachable through allocation; pinning it still works.
#[test]
fn agy_at_zero_is_unreachable_unless_pinned() {
    assert!(
        boss_engine_driver::DriverRegistry::default()
            .get(DRIVER_SLUG_AGY)
            .is_some(),
        "agy must be registered for a 100% share to be reachable",
    );
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 50, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = crate::test_support::create_test_chore_manual(&db, &product.id, "agy at zero");
    let decision =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_ne!(decision.driver.as_deref(), Some("agy"));
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&chore.id])
        .unwrap();
    let pinned =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_eq!(pinned.reason, REASON_EXPLICIT);
    assert_eq!(pinned.driver.as_deref(), Some("agy"));
}

/// agy-3p at 0% is unreachable through allocation; pinning it still works.
#[test]
fn agy_3p_at_zero_is_unreachable_unless_pinned() {
    assert!(
        boss_engine_driver::DriverRegistry::default()
            .get(DRIVER_SLUG_AGY_3P)
            .is_some(),
        "agy-3p must be registered so a pin can reach it at 0%",
    );
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 50, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = crate::test_support::create_test_chore_manual(&db, &product.id, "agy-3p at zero");
    let decision =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_ne!(decision.driver.as_deref(), Some(DRIVER_SLUG_AGY_3P));
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy-3p' WHERE id=?1", [&chore.id])
        .unwrap();
    let pinned =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_eq!(pinned.reason, REASON_EXPLICIT);
    assert_eq!(pinned.driver.as_deref(), Some(DRIVER_SLUG_AGY_3P));
}

/// Restricting to a subset keeps allocation inside that subset for every
/// bucket, and keeps it deterministic — the same row, split and eligible
/// set always give the same answer.
#[test]
fn allocation_stays_inside_a_restricted_eligible_set() {
    let split = DriverTrafficSplit::new(20, 50, 30, 0);
    let eligible = [DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE];
    for i in 0..200 {
        let id = format!("task_{i}");
        let driver = allocate_among(split, &id, &TaskKind::Investigation, &eligible).unwrap();
        assert!(eligible.contains(&driver), "{id} allocated to ineligible {driver}");
        assert_eq!(
            driver,
            allocate_among(split, &id, &TaskKind::Investigation, &eligible).unwrap(),
            "allocation must be deterministic for {id}",
        );
    }
}

/// End-to-end: a driver at 0 receives literally zero eligible rows, across a
/// wide spread of work item ids (not a hand-picked one that happens to hash
/// into a convenient bucket). Run for each driver in turn, so "zero is zero"
/// is checked for every driver in the split.
#[test]
fn a_driver_at_zero_receives_no_rows_end_to_end() {
    for (split, zeroed) in [
        (DriverTrafficSplit::new(20, 50, 30, 0), DRIVER_SLUG_AGY),
        (DriverTrafficSplit::new(20, 50, 30, 0), DRIVER_SLUG_AGY_3P),
        (DriverTrafficSplit::new(0, 50, 50, 0), DRIVER_SLUG_GROK),
        (DriverTrafficSplit::new(50, 0, 50, 0), DRIVER_SLUG_CLAUDE),
        (DriverTrafficSplit::new(50, 50, 0, 0), DRIVER_SLUG_CODEX),
        (DriverTrafficSplit::with_agy_3p(20, 30, 30, 20, 0), DRIVER_SLUG_AGY_3P),
    ] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(split).unwrap();
        let product = create_test_product(&db);
        for driver in allocated_drivers(&db, &product.id, 200) {
            assert_ne!(
                driver.as_deref(),
                Some(zeroed),
                "{zeroed} is at 0 under {split:?} and must receive nothing",
            );
        }
    }
}

/// Five of six shares at zero: every eligible row goes to the funded registered driver.
#[test]
fn sole_funded_driver_receives_every_allocated_row() {
    for (split, expected) in [
        (DriverTrafficSplit::new(100, 0, 0, 0), DRIVER_SLUG_GROK),
        (DriverTrafficSplit::new(0, 100, 0, 0), DRIVER_SLUG_CLAUDE),
        (DriverTrafficSplit::new(0, 0, 100, 0), DRIVER_SLUG_CODEX),
        (DriverTrafficSplit::new(0, 0, 0, 100), DRIVER_SLUG_AGY),
        (DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100), DRIVER_SLUG_AGY_3P),
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.set_driver_traffic_split(split).unwrap();
        for i in 0..50 {
            let chore = crate::test_support::create_test_chore_manual(&db, &product.id, format!("sole share {i}"));
            let decision =
                decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
            assert_eq!(decision.reason, REASON_ALLOCATION);
            assert_eq!(decision.driver.as_deref(), Some(expected), "under {split:?}");
            assert!(
                decision
                    .split_at_decision
                    .unwrap()
                    .zero_share_exclusions()
                    .iter()
                    .all(|line| !line.starts_with(&format!("{expected} "))),
                "{decision:?}"
            );
        }
    }
}

/// The decision records the split it was measured against, so the experiment
/// can actually be evaluated after the fact.
#[test]
fn allocation_records_the_split_it_was_decided_under() {
    let (_dir, db) = open_db();
    let split = DriverTrafficSplit::new(25, 50, 25, 0);
    db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "recorded chore");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.split_at_decision, Some(split));
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert!(decision.driver.is_some(), "allocation always names a driver");
}

/// An explicit `--driver` on the row always wins, regardless of the split.
#[test]
fn explicit_row_driver_overrides_allocation() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "explicit-driver chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some("copilot".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some("copilot"));
    assert_eq!(decision.reason, REASON_EXPLICIT);
    assert_eq!(decision.split_at_decision, None);
}

/// A product that pinned a `default_driver` has expressed a preference, so
/// allocation does not decide its rows. This is what makes the shipped
/// default byte-for-byte behaviour-preserving for such a product, rather
/// than silently dragging it onto `claude`.
#[test]
fn product_default_driver_overrides_allocation() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    db.update_work_item(
        &product.id,
        WorkItemPatch {
            default_driver: Some("copilot".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let chore = create_test_chore(&db, &product.id, "product-pinned chore");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some("copilot"));
    assert_eq!(decision.reason, REASON_EXPLICIT);
}

/// A product `default_driver` of `grok` is a default, not a row-level pin.
/// On a Design/Investigation-tier row, grok clears the ordinary capability
/// gate (it declares `StructuredOutput`/`ToolUseInterception`) but has no
/// dedicated tier model (`ModelMenu::design_investigation_model` is `None`),
/// so honouring it as `explicit` would wedge spawn with
/// `IneligibleDesignInvestigationDriver` for every design/investigation row
/// in the product. It must instead yield to allocation among the eligible
/// tier drivers, exactly like a gate-failing pin.
#[test]
fn design_row_with_grok_product_default_yields_to_allocation_instead_of_wedging() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(50, 0, 50, 0))
        .unwrap();
    let product = create_test_product(&db);
    db.update_work_item(
        &product.id,
        WorkItemPatch {
            default_driver: Some(DRIVER_SLUG_GROK.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let design = create_test_chore(&db, &product.id, "design under grok product default");
    set_task_kind(&db, &design.id, &TaskKind::Design);
    let execution = create_ready_chore_execution(&db, &design.id);

    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(
        decision.reason, REASON_ALLOCATION,
        "a tier row's grok product default must yield to allocation, not record explicit",
    );
    assert!(
        decision
            .driver
            .as_deref()
            .is_some_and(|driver| driver == DRIVER_SLUG_CLAUDE || driver == DRIVER_SLUG_CODEX),
        "design row must allocate between claude/codex once the grok product default yields, got {:?}",
        decision.driver,
    );
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap(),
        decision.driver,
        "live lookup must match what was actually allocated, matching what resolve_spawn_config_in would run on",
    );
}

#[test]
fn incompatible_model_override_fails_instead_of_reviving_zero_share_driver() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "model-pinned chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            model_override: Some("opus".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let err =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap_err();
    assert!(err.to_string().contains("0 share"), "{err}");
}

/// Same work item id → same decision, deterministically, across repeated
/// (re-)dispatch of independent execution rows — the whole point of hashing
/// the id instead of rolling per attempt.
#[test]
fn same_work_item_id_is_stable_across_repeated_dispatch() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(33, 33, 34, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "retried chore");
    let first = create_ready_chore_execution(&db, &chore.id);
    let second = create_ready_chore_execution(&db, &chore.id);
    let d1 = db.get_execution_driver_decision(&first.id).unwrap().unwrap();
    let d2 = db.get_execution_driver_decision(&second.id).unwrap().unwrap();
    assert_eq!(
        d1.driver, d2.driver,
        "same work item id must resolve to the same driver every time",
    );
}

/// Changing the split does not rewrite a decision already recorded. A row
/// cannot flip driver between attempts of the same dispatch, and work
/// already dispatched is never reassigned.
#[test]
fn changing_the_split_does_not_rewrite_an_existing_decision() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "already-decided chore");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let before = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(before.driver.as_deref(), Some(DRIVER_SLUG_CODEX));

    db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
        .unwrap();
    let after = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(after, before, "an existing decision must never be recomputed");
}

/// A driver pinned on the row AFTER its execution already exists still wins.
/// Before dispatch revalidation, the pin is still read live —
/// "an explicit driver on the row always wins" is about the row, not about
/// the instant the execution was created.
#[test]
fn a_pin_applied_after_the_execution_exists_still_wins() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "late-pin chore");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "unpinned row must route to its allocation",
    );

    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some("copilot".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some("copilot"),
        "a pin applied after the execution row exists must still win over the allocation",
    );

    // And removing it again falls back to the allocation, not to a stale
    // recorded pin.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some(String::new()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
    );
}

/// A product pin applied after the fact wins over the allocation too, and
/// the row's own pin still outranks it.
#[test]
fn a_product_pin_applied_after_the_execution_exists_still_wins() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "late-product-pin chore");
    let execution = create_ready_chore_execution(&db, &chore.id);

    db.update_work_item(
        &product.id,
        WorkItemPatch {
            default_driver: Some("copilot".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some("copilot"),
    );

    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some("cursor".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some("cursor"),
        "the row's own pin outranks the product pin",
    );
}

/// An allocated row with no pin anywhere actually routes to the driver the
/// split chose — the recorded decision is not an inert audit trail.
#[test]
fn an_allocated_row_routes_to_its_allocated_driver() {
    for (split, expected) in [
        (DriverTrafficSplit::new(100, 0, 0, 0), DRIVER_SLUG_GROK),
        (DriverTrafficSplit::new(0, 0, 100, 0), DRIVER_SLUG_CODEX),
        (DriverTrafficSplit::new(0, 100, 0, 0), DRIVER_SLUG_CLAUDE),
    ] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(split).unwrap();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "routed chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some(expected),
            "under {split:?}",
        );
    }
}

/// A decision row written by the superseded percentage scheme still reads
/// back with its own reason rather than degrading to `default`, and its
/// driver still routes.
#[test]
fn legacy_percentage_decision_rows_still_read_back() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "legacy chore");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE execution_driver_decisions SET driver = ?1, reason = ?2, split_at_decision = NULL WHERE execution_id = ?3",
        params![DRIVER_SLUG_CODEX, REASON_LEGACY_PERCENTAGE, &execution.id],
    )
    .unwrap();
    drop(conn);

    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_LEGACY_PERCENTAGE);
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CODEX));
    assert_eq!(decision.split_at_decision, None);
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some(DRIVER_SLUG_CODEX),
        "a legacy decision must still route",
    );
}

#[test]
fn set_driver_traffic_split_overwrites_an_unreadable_persisted_row() {
    for raw in [r#"{"grok":50,"claude":50,"codex":50,"agy":0}"#, "not json"] {
        let (_dir, db) = open_db();
        db.set_metadata(METADATA_KEY_DRIVER_TRAFFIC_SPLIT, raw).unwrap();
        assert!(db.get_driver_traffic_split().is_err());
        let incoming = DriverTrafficSplit::new(0, 40, 30, 30);
        let repaired = db.set_driver_traffic_split(incoming).unwrap();
        assert_eq!(repaired, DriverTrafficSplit::new(0, 40, 30, 30));
        assert_eq!(db.get_driver_traffic_split().unwrap(), repaired);
    }
}

#[test]
fn kiro_registration_preserves_saved_shares_and_zero_share_exclusion() {
    let (_dir, db) = open_db();
    assert_eq!(db.get_driver_traffic_split().unwrap().kiro, 0);
    db.set_metadata(
        METADATA_KEY_DRIVER_TRAFFIC_SPLIT,
        r#"{"grok":10,"claude":20,"codex":30,"agy":25,"agy-3p":15}"#,
    )
    .unwrap();
    let legacy = db.get_driver_traffic_split().unwrap();
    assert_eq!(legacy, DriverTrafficSplit::with_agy_3p(10, 20, 30, 25, 15));
    assert!(
        legacy
            .zero_share_exclusions()
            .contains(&"kiro excluded: 0% share".to_owned())
    );
    let funded = DriverTrafficSplit {
        kiro: 10,
        claude: 10,
        ..legacy
    };
    db.set_driver_traffic_split(funded).unwrap();
    assert_eq!(db.get_driver_traffic_split().unwrap(), funded);
    assert!(
        boss_engine_driver::DriverRegistry::default()
            .get(boss_protocol::DRIVER_SLUG_KIRO)
            .is_some()
    );
    assert!(
        eligible_drivers_for(&TaskKind::Chore, &ExecutionKind::ChoreImplementation, None, false)
            .contains(&boss_protocol::DRIVER_SLUG_KIRO)
    );
    db.set_driver_traffic_split(legacy).unwrap();
    let product = create_test_product(&db);
    assert!(
        allocated_drivers(&db, &product.id, 100)
            .iter()
            .all(|driver| driver.as_deref() != Some(boss_protocol::DRIVER_SLUG_KIRO))
    );
}

#[test]
fn kiro_can_be_allocated_only_after_explicitly_funding_its_share() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit {
        kiro: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
    let product = create_test_product(&db);
    assert!(
        allocated_drivers(&db, &product.id, 20)
            .iter()
            .all(|driver| driver.as_deref() == Some("kiro"))
    );
}

#[test]
fn bedrock_defaults_to_zero_and_can_be_funded_without_changing_saved_legacy_shares() {
    let (_dir, db) = open_db();
    db.set_metadata(
        METADATA_KEY_DRIVER_TRAFFIC_SPLIT,
        r#"{"grok":10,"claude":20,"codex":30,"agy":15,"agy-3p":15,"kiro":10}"#,
    )
    .unwrap();
    let legacy = db.get_driver_traffic_split().unwrap();
    assert_eq!(legacy.bedrock, 0);
    assert_eq!(legacy.total(), 100);
    let product = create_test_product(&db);
    assert!(
        allocated_drivers(&db, &product.id, 100)
            .iter()
            .all(|driver| driver.as_deref() != Some("bedrock"))
    );
    let funded = DriverTrafficSplit {
        bedrock: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    db.set_driver_traffic_split(funded).unwrap();
    assert_eq!(db.get_driver_traffic_split().unwrap(), funded);
    let product = create_test_product_named(&db, "Bedrock funded");
    assert!(
        allocated_drivers(&db, &product.id, 20)
            .iter()
            .all(|driver| driver.as_deref() == Some("bedrock"))
    );
}

#[test]
fn standard_path_independently_enabled_distinguishes_runnable_pins_and_capability_fallbacks_from_dormant_history() {
    use crate::test_support::create_test_chore_manual;
    let (_dir, db) = open_db();
    let claude_only = DriverTrafficSplit::new(0, 100, 0, 0);
    let codex_only = DriverTrafficSplit::new(0, 0, 100, 0);
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();

    let product = create_test_product(&db);
    let allocated_item = create_test_chore_manual(&db, &product.id, "Allocated item");
    let allocated_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&allocated_item.id)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &allocated_exec.id)
            .unwrap()
    );

    // A dormant manual/bounced todo card (`autostart = 0`) pinned to bedrock does not self-dispatch.
    let dormant_pinned = create_test_chore_manual(&db, &product.id, "Dormant pinned");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = 'bedrock' WHERE id = ?1",
            [&dormant_pinned.id],
        )
        .unwrap();
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &allocated_exec.id)
            .unwrap()
    );

    // Turning autostart on makes that pinned card runnable independently of traffic share.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET autostart = 1 WHERE id = ?1", [&dormant_pinned.id])
        .unwrap();
    assert!(
        db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &allocated_exec.id)
            .unwrap()
    );

    // Archiving or clearing the runnable pin removes the independent path again.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&dormant_pinned.id])
        .unwrap();
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &allocated_exec.id)
            .unwrap()
    );

    // Zero-share capability fallback (`ConflictResolution` when claude=bedrock=0 and codex=100)
    // stays independently enabled on claude while all capable drivers remain at 0%, and clears
    // once another capable driver is funded.
    db.set_driver_traffic_split(codex_only).unwrap();
    let conflict_item = create_test_chore_manual(&db, &product.id, "Conflict item");
    let conflict_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&conflict_item.id)
                .kind(ExecutionKind::ConflictResolution)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    assert_eq!(
        db.get_execution_driver_decision(&conflict_exec.id)
            .unwrap()
            .unwrap()
            .reason,
        REASON_CAPABILITY
    );
    assert!(
        db.standard_path_independently_enabled_at_zero_share("claude", codex_only, &conflict_exec.id)
            .unwrap()
    );
    let bedrock_funded = DriverTrafficSplit {
        bedrock: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("claude", bedrock_funded, &conflict_exec.id)
            .unwrap()
    );
}

#[test]
fn standard_path_independently_enabled_ignores_historical_explicit_and_covers_active_statuses() {
    use crate::test_support::create_test_chore_manual;
    let (_dir, db) = open_db();
    let claude_only = DriverTrafficSplit::new(0, 100, 0, 0);
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();

    let product = create_test_product(&db);
    let item = create_test_chore_manual(&db, &product.id, "Pinned then cleared");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'bedrock' WHERE id = ?1", [&item.id])
        .unwrap();
    let failed_explicit = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    assert_eq!(
        db.get_execution_driver_decision(&failed_explicit.id)
            .unwrap()
            .unwrap()
            .reason,
        REASON_EXPLICIT
    );
    // Clear the pin: the historical REASON_EXPLICIT row on the failed execution
    // must NOT keep the path enabled at 0% traffic share.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = NULL WHERE id = ?1", [&item.id])
        .unwrap();
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &failed_explicit.id)
            .unwrap()
    );

    // Active explicit executions in queued, claimed, and waiting_human DO keep the path enabled.
    for status in [
        ExecutionStatus::Queued,
        ExecutionStatus::Claimed,
        ExecutionStatus::WaitingHuman,
    ] {
        let other = create_test_chore_manual(&db, &product.id, format!("Active {}", status.as_str()));
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver = 'bedrock' WHERE id = ?1", [&other.id])
            .unwrap();
        let active_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&other.id)
                    .kind(ExecutionKind::TaskImplementation)
                    .status(status.clone())
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver = NULL WHERE id = ?1", [&other.id])
            .unwrap();
        assert!(
            db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &failed_explicit.id)
                .unwrap(),
            "explicit execution in status {} must keep path enabled",
            status.as_str()
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&active_exec.id],
            )
            .unwrap();
    }
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("bedrock", claude_only, &failed_explicit.id)
            .unwrap()
    );
}

#[test]
fn standard_path_independently_enabled_evaluates_capability_fallback_regardless_of_stored_reason_and_hosts() {
    use crate::test_support::create_test_chore_manual;
    let (_dir, db) = open_db();
    let claude_only = DriverTrafficSplit::new(0, 100, 0, 0);
    let codex_only = DriverTrafficSplit::new(0, 0, 100, 0);
    db.set_driver_traffic_split(claude_only).unwrap();

    let product = create_test_product(&db);
    let conflict_item = create_test_chore_manual(&db, &product.id, "Allocated conflict");
    let conflict_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&conflict_item.id)
                .kind(ExecutionKind::ConflictResolution)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    // Recorded REASON_ALLOCATION when claude was funded.
    assert_eq!(
        db.get_execution_driver_decision(&conflict_exec.id)
            .unwrap()
            .unwrap()
            .reason,
        REASON_ALLOCATION
    );

    // Switching to codex=100 (claude=bedrock=0) activates zero-share capability fallback
    // for ConflictResolution on claude even though the failed execution recorded REASON_ALLOCATION.
    assert!(
        db.standard_path_independently_enabled_at_zero_share("claude", codex_only, &conflict_exec.id)
            .unwrap()
    );

    // With host-capability filtering enabled and claude absent from enabled hosts,
    // claude is no longer an eligible fallback target.
    db.set_metadata("traffic_split_host_capability", "true").unwrap();
    db.replace_auto_host_capabilities("local", &["drivers-probed=true".into(), "driver=codex".into()])
        .unwrap();
    assert!(
        !db.standard_path_independently_enabled_at_zero_share("claude", codex_only, &conflict_exec.id)
            .unwrap()
    );

    // Re-adding claude on the enabled host restores eligibility.
    db.replace_auto_host_capabilities(
        "local",
        &[
            "drivers-probed=true".into(),
            "driver=codex".into(),
            "driver=claude".into(),
        ],
    )
    .unwrap();
    assert!(
        db.standard_path_independently_enabled_at_zero_share("claude", codex_only, &conflict_exec.id)
            .unwrap()
    );
}
