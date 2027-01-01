use std::sync::mpsc::{Sender, channel};

use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore_manual, create_test_product_named, seed_daily_automation,
};

const REPO: &str = "git@github.com:acme/widget.git";

struct FnRouter<F>(F);

impl<F> ShadowRouter for FnRouter<F>
where
    F: Fn(&ShadowRouteRequest) -> Result<ShadowRoute> + Send + Sync + 'static,
{
    fn route(&self, _: &RouterFleetInputs, request: &ShadowRouteRequest, _: i64) -> Result<ShadowRoute> {
        (self.0)(request)
    }
}

fn chosen() -> ShadowRoute {
    ShadowRoute::builder()
        .policy_digest("v1:test")
        .work_class("implementation")
        .band("start")
        .tier("standard")
        .chosen_driver("codex")
        .basis("weighted")
        .decision_json(serde_json::json!({}))
        .build()
}

fn install<F>(db: &WorkDb, route: F)
where
    F: Fn(&ShadowRouteRequest) -> Result<ShadowRoute> + Send + Sync + 'static,
{
    db.install_shadow_router(Arc::new(FnRouter(route))).unwrap();
}

/// A router that reports the fleet each execution is routed against.
struct FleetRouter<F>(F);

impl<F> ShadowRouter for FleetRouter<F>
where
    F: Fn(&RouterFleetInputs, &str) + Send + Sync + 'static,
{
    fn route(&self, fleet: &RouterFleetInputs, request: &ShadowRouteRequest, _: i64) -> Result<ShadowRoute> {
        (self.0)(fleet, &request.execution_id);
        Ok(chosen())
    }
}

/// Install a router that records what it is asked.
fn install_recording(db: &WorkDb) -> Arc<Mutex<Vec<ShadowRouteRequest>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    install(db, move |request| {
        sink.lock().unwrap().push(request.clone());
        Ok(chosen())
    });
    seen
}

/// [`chosen`] with another driver: identical outcomes are not recorded twice.
fn chosen_as(driver: &str) -> ShadowRoute {
    let mut route = chosen();
    route.chosen_driver = Some(driver.to_owned());
    route
}

/// Routes away from codex once the fleet shows a Kiro CLI refusal.
struct RefusalRouter;

impl ShadowRouter for RefusalRouter {
    fn route(&self, fleet: &RouterFleetInputs, _: &ShadowRouteRequest, _: i64) -> Result<ShadowRoute> {
        let held = fleet.cli_refusals.contains_key("kiro");
        Ok(chosen_as(if held { "claude" } else { "codex" }))
    }
}

/// A chore in a product of its own.
fn chore(db: &WorkDb, name: &str) -> Task {
    let product = create_test_product_named(db, &format!("product-{name}"));
    create_test_chore_manual(db, product.id, name)
}

fn create(db: &WorkDb, work_item_id: &str, kind: ExecutionKind) -> String {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(kind)
            .repo_remote_url(REPO)
            .build(),
    )
    .unwrap()
    .id
}

type LegacyRow = (Option<String>, String, Option<String>);

fn legacy_row(db: &WorkDb, execution_id: &str) -> Option<LegacyRow> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT driver, reason, split_at_decision FROM execution_driver_decisions WHERE execution_id = ?1",
            [execution_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .unwrap()
}

fn shadow_rows(db: &WorkDb, execution_id: &str) -> Vec<RouteDecision> {
    db.flush_route_shadow();
    db.list_route_decisions_for_execution(execution_id).unwrap()
}

/// Create one execution of every kind, returning each one's legacy decision.
fn launch_every_kind(shadow: bool) -> Vec<(ExecutionKind, Option<LegacyRow>, Vec<RouteDecision>)> {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_router_flags([(ROUTER_SHADOW_FLAG, shadow)]).unwrap();
    install(&db, |_| Ok(chosen()));
    ExecutionKind::ALL
        .iter()
        .map(|kind| {
            let task = chore(&db, kind.as_str());
            let id = create(&db, &task.id, kind.clone());
            (kind.clone(), legacy_row(&db, &id), shadow_rows(&db, &id))
        })
        .collect()
}

#[test]
fn every_kind_gets_a_shadow_beside_an_unchanged_legacy_decision() {
    let on = launch_every_kind(true);
    let off = launch_every_kind(false);
    for ((kind, legacy_on, shadows_on), (_, legacy_off, shadows_off)) in on.into_iter().zip(off) {
        assert_eq!(
            legacy_on, legacy_off,
            "{kind:?}: the legacy decision must not depend on the flag"
        );
        assert!(shadows_off.is_empty(), "{kind:?}: flag off records nothing");
        assert_eq!(shadows_on.len(), 1, "{kind:?}");
        assert_eq!(shadows_on[0].mode, ROUTE_MODE_SHADOW);
        if let Some((Some(driver), _, _)) = legacy_on {
            assert_eq!(
                shadows_on[0].legacy_driver.as_deref(),
                Some(driver.as_str()),
                "{kind:?}"
            );
        }
    }
}

#[test]
fn the_dedicated_insert_paths_are_shadowed_too() {
    let db = WorkDb::open_in_memory().unwrap();
    let seen = install_recording(&db);
    let product = create_test_product_named(&db, "dedicated");

    let answer = db.create_answer_agent_execution("comment_1", REPO).unwrap().id;
    let automation = seed_daily_automation(&db, &product.id);
    let triage = db.create_automation_triage_execution(&automation.id, REPO).unwrap().id;

    for id in [&answer, &triage] {
        let rows = shadow_rows(&db, id);
        assert_eq!(rows.len(), 1, "{id}");
        assert!(rows[0].legacy_driver.is_some(), "{id}");
    }
    // The legacy path records nothing for an answer agent: it runs on the
    // default driver.
    let snapshot: serde_json::Value =
        serde_json::from_str(shadow_rows(&db, &answer)[0].snapshot_json.as_deref().unwrap()).unwrap();
    assert_eq!(snapshot["legacy"]["driver"], boss_engine_effort::ENGINE_DEFAULT_DRIVER);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[test]
fn an_answer_agent_runs_under_the_document_owners_product() {
    const DOC_REPO: &str = "git@github.com:spinyfin/mono.git";
    let db = WorkDb::open_in_memory().unwrap();
    let seen = install_recording(&db);
    let product = create_test_product_named(&db, "documented");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET default_driver = 'codex' WHERE id = ?1",
            [&product.id],
        )
        .unwrap();
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("doc owner")
                .build(),
        )
        .unwrap();
    db.set_task_doc_pointer(&investigation.id, Some(DOC_REPO), Some("main"), Some("docs/design.md"))
        .unwrap();
    let comment = db
        .create_comment(crate::CreateCommentInput {
            artifact_kind: "pr_doc".into(),
            artifact_id: format!("pr_doc:{DOC_REPO}:main:docs/design.md"),
            doc_version: "v1".into(),
            anchor: boss_protocol::CommentAnchor {
                exact: "x".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: "question".into(),
            author: "human".into(),
            plain_text_projection_version: 0,
        })
        .unwrap();

    let id = db.create_answer_agent_execution(&comment.id, DOC_REPO).unwrap().id;

    let row = shadow_rows(&db, &id).remove(0);
    assert_eq!(row.legacy_driver.as_deref(), Some("codex"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].product.as_deref(), Some(product.slug.as_str()));
    assert_eq!(seen[0].product_default_driver.as_deref(), Some("codex"));
}

#[test]
fn an_admitted_execution_is_not_counted_against_its_own_cap() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = create(&db, &chore(&db, "other").id, ExecutionKind::ChoreImplementation);
    let holder = create(&db, &chore(&db, "holder").id, ExecutionKind::ChoreImplementation);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'claimed', driver = 'bedrock' WHERE id = ?1",
            [&holder],
        )
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    db.install_shadow_router(Arc::new(FleetRouter(move |fleet: &RouterFleetInputs, id: &str| {
        let live = fleet.live.iter().any(|row| row.execution_id == id);
        let occupancy = fleet.bedrock_concurrency.as_ref().map(|cap| cap.occupancy);
        sink.lock().unwrap().push((id.to_owned(), live, occupancy));
    })))
    .unwrap();

    // The second decision reuses the fleet the first one read.
    for id in [&first, &holder] {
        mark_decision(&db.connect().unwrap(), id);
    }
    db.flush_route_shadow();

    assert_eq!(
        *seen.lock().unwrap(),
        [(first, false, Some(1)), (holder, false, Some(0))],
    );
}

#[test]
fn a_changed_legacy_reason_or_exclusion_adds_a_row() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |_| Ok(chosen()));
    let task = chore(&db, "explained");
    let id = create(&db, &task.id, ExecutionKind::ChoreImplementation);
    db.flush_route_shadow();
    let rows_after = |reason: &str, exclusion: &str| {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE execution_driver_decisions SET reason = ?2, split_at_decision = ?3 WHERE execution_id = ?1",
                params![id, reason, serde_json::json!({ "exclusions": [exclusion] }).to_string()],
            )
            .unwrap();
        mark_decision(&db.connect().unwrap(), &id);
        shadow_rows(&db, &id).len()
    };

    let overflow = crate::driver_allocation::REASON_ALLOCATION_OVERFLOW;
    assert_eq!(rows_after(overflow, "codex: no enabled host"), 2);
    assert_eq!(rows_after(overflow, "codex: no enabled host"), 2);
    assert_eq!(rows_after(overflow, "kiro: no enabled host"), 3);
    assert_eq!(rows_after("other_reason", "kiro: no enabled host"), 4);
}

#[test]
fn admission_leaves_the_legacy_decision_unchanged_by_the_flag() {
    let admit = |shadow: bool| {
        let db = WorkDb::open_in_memory().unwrap();
        db.set_router_flags([(ROUTER_SHADOW_FLAG, shadow)]).unwrap();
        install(&db, |_| Ok(chosen()));
        ExecutionKind::ALL
            .iter()
            .map(|kind| {
                let task = chore(&db, kind.as_str());
                let id = db
                    .create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(task.id)
                            .kind(kind.clone())
                            .status(ExecutionStatus::Ready)
                            .repo_remote_url(REPO)
                            .build(),
                    )
                    .unwrap()
                    .id;
                let claim = format!("{:?}", db.claim_execution_for_dispatch(&id).unwrap());
                let refresh = db.refresh_execution_driver_decision(&id).map_err(|err| err.to_string());
                let status = db.get_execution(&id).unwrap().status;
                assert_eq!(shadow_rows(&db, &id).is_empty(), !shadow, "{kind:?}");
                let legacy = legacy_row(&db, &id);
                (kind.clone(), claim, format!("{refresh:?}"), status, legacy)
            })
            .collect::<Vec<_>>()
    };

    let on = admit(true);
    assert!(on.iter().any(|row| row.3 == ExecutionStatus::Claimed), "{on:?}");
    assert_eq!(on, admit(false));
}

#[test]
fn a_rolled_back_start_failure_records_no_outcome() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |_| Ok(chosen()));
    let task = chore(&db, "rolled-back");
    let id = create_ready_chore_execution(&db, task.id).id;
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_runs BEFORE INSERT ON work_runs
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    db.record_pre_start_failure(&id, "agent-1", None, "spawn failed", &[])
        .unwrap_err();

    assert_eq!(shadow_rows(&db, &id)[0].launch_outcome, None);
}

#[test]
fn owner_pins_reach_the_router_except_for_review_kinds() {
    let db = WorkDb::open_in_memory().unwrap();
    let seen = install_recording(&db);
    let task = chore(&db, "pinned");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'codex' WHERE id = ?1", [&task.id])
        .unwrap();

    create(&db, &task.id, ExecutionKind::ChoreImplementation);
    let review_task = chore(&db, "reviewed");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'codex' WHERE id = ?1", [&review_task.id])
        .unwrap();
    create(&db, &review_task.id, ExecutionKind::PrReview);
    db.flush_route_shadow();

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].pinned_driver.as_deref(), Some("codex"));
    assert_eq!(seen[1].pinned_driver, None);
}

#[test]
fn a_router_fault_leaves_the_legacy_decision_and_later_shadows_intact() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |request| match request.execution_kind {
        ExecutionKind::ChoreImplementation => anyhow::bail!("router fault"),
        ExecutionKind::TaskImplementation => panic!("router panic"),
        _ => Ok(chosen()),
    });

    for kind in [ExecutionKind::ChoreImplementation, ExecutionKind::TaskImplementation] {
        let task = chore(&db, kind.as_str());
        let id = create(&db, &task.id, kind);
        assert!(shadow_rows(&db, &id).is_empty());
        assert!(legacy_row(&db, &id).is_some());
    }

    let task = chore(&db, "after");
    let id = create(&db, &task.id, ExecutionKind::CiRemediation);
    assert_eq!(shadow_rows(&db, &id).len(), 1);
}

#[test]
fn a_slow_router_does_not_delay_the_legacy_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    let (release, blocked) = channel::<()>();
    let blocked = Mutex::new(blocked);
    install(&db, move |_| {
        blocked.lock().unwrap().recv()?;
        Ok(chosen())
    });
    let first = chore(&db, "first");
    let second = chore(&db, "second");

    // Both return while the router is still inside its first call.
    let first = create(&db, &first.id, ExecutionKind::ChoreImplementation);
    let second = create(&db, &second.id, ExecutionKind::ChoreImplementation);
    assert!(legacy_row(&db, &second).is_some());
    assert!(db.list_route_decisions_for_execution(&first).unwrap().is_empty());

    for _ in 0..2 {
        Sender::send(&release, ()).unwrap();
    }
    assert_eq!(shadow_rows(&db, &first).len(), 1);
    assert_eq!(shadow_rows(&db, &second).len(), 1);
}

#[test]
fn the_launch_outcome_lands_on_the_shadow_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |_| Ok(chosen()));
    let task = chore(&db, "outcome");
    let id = create(&db, &task.id, ExecutionKind::ChoreImplementation);
    let outcome = || shadow_rows(&db, &id)[0].launch_outcome.clone();

    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_STARTED);
    assert_eq!(outcome().as_deref(), Some(ROUTE_LAUNCH_OUTCOME_STARTED));
    // A start that then fails before its brief is corrected, and stays so.
    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF);
    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_STARTED);
    assert_eq!(outcome().as_deref(), Some(ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF));
}

#[test]
fn a_recorded_start_failure_marks_the_shadow_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |_| Ok(chosen()));
    let task = chore(&db, "fails");
    let id = create_ready_chore_execution(&db, task.id).id;

    db.record_pre_start_failure(&id, "agent-1", None, "spawn failed", &[])
        .unwrap();

    assert_eq!(
        shadow_rows(&db, &id)[0].launch_outcome.as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF),
    );
}

#[test]
fn only_router_flags_are_stored() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_router_flags([("router", true), ("route_later", false), ("routine", true)])
        .unwrap();

    let stored = db
        .get_metadata(crate::route_flags::ROUTER_FLAGS_METADATA_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stored).unwrap(),
        serde_json::json!({ "route_later": false, "router": true }),
    );
}

#[test]
fn the_legacy_reason_and_split_are_kept_for_comparison() {
    let db = WorkDb::open_in_memory().unwrap();
    let task = chore(&db, "compared");
    let id = create(&db, &task.id, ExecutionKind::ChoreImplementation);
    let split = serde_json::json!({
        "exclusions": ["codex: no enabled host"],
        "overflow_from": "kiro",
        "trial_key": "some_trial",
        "trial_arm": "control",
    });
    db.connect()
        .unwrap()
        .execute(
            "UPDATE execution_driver_decisions SET reason = ?2, split_at_decision = ?3 WHERE execution_id = ?1",
            params![
                id,
                crate::driver_allocation::REASON_ALLOCATION_OVERFLOW,
                split.to_string()
            ],
        )
        .unwrap();
    install(&db, |_| Ok(chosen()));
    crate::route_shadow::mark_decision(&db.connect().unwrap(), &id);

    let row = shadow_rows(&db, &id).remove(0);
    assert_eq!(row.trial_key.as_deref(), Some("some_trial"));
    assert_eq!(row.trial_arm.as_deref(), Some("control"));
    let snapshot: serde_json::Value = serde_json::from_str(row.snapshot_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        snapshot["legacy"]["reason"],
        crate::driver_allocation::REASON_ALLOCATION_OVERFLOW
    );
    assert_eq!(snapshot["legacy"]["split_at_decision"], split);
}

#[test]
fn failed_shadow_evaluation_is_retried_while_inputs_are_unchanged() {
    let db = WorkDb::open_in_memory().unwrap();
    let fail_once = std::sync::atomic::AtomicBool::new(true);
    install(&db, move |_| {
        if fail_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("injected router failure");
        }
        Ok(chosen())
    });
    let id = create(&db, &chore(&db, "fail-once").id, ExecutionKind::ChoreImplementation);
    db.flush_route_shadow();
    assert!(
        shadow_rows(&db, &id).is_empty(),
        "a failed evaluation must not leave a decision row"
    );

    mark_decision_if_inputs_changed(&db.connect().unwrap(), &id);
    assert_eq!(
        shadow_rows(&db, &id).len(),
        1,
        "an unchanged retry after a failed evaluation must record a decision"
    );
}

#[test]
fn failed_decide_keeps_launch_outcome_off_older_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (started_tx, started_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let started_tx = Mutex::new(Some(started_tx));
    let release_rx = Mutex::new(release_rx);
    let router_fail = Arc::clone(&fail);
    install(&db, move |_| {
        if router_fail.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            anyhow::bail!("injected router failure");
        }
        Ok(chosen())
    });
    let task = chore(&db, "outcome-attribution");
    let id = create_ready_chore_execution(&db, task.id).id;
    db.flush_route_shadow();
    let rows = shadow_rows(&db, &id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].launch_outcome, None);

    // Queue a failing evaluation with the launch outcome behind it.
    fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let conn = db.connect().unwrap();
    mark_decision(&conn, &id);
    mark_launch_outcome(&conn, &id, ROUTE_LAUNCH_OUTCOME_STARTED);
    drop(conn);
    started_rx.recv().unwrap();
    release_tx.send(()).unwrap();
    db.flush_route_shadow();

    let rows = shadow_rows(&db, &id);
    assert_eq!(rows.len(), 1, "failed evaluation must not add a decision");
    assert_eq!(
        rows[0].launch_outcome, None,
        "an outcome queued behind the failed evaluation must not land on the old decision"
    );

    // Outcomes submitted after the failure are likewise unattributed, not
    // just the first one.
    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_STARTED);
    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF);
    assert_eq!(shadow_rows(&db, &id)[0].launch_outcome, None);

    // The unchanged retry still runs, and its outcome reaches the new row.
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    mark_decision_if_inputs_changed(&db.connect().unwrap(), &id);
    assert_eq!(shadow_rows(&db, &id).len(), 2);
    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_STARTED);
    let rows = shadow_rows(&db, &id);
    assert_eq!(rows[0].launch_outcome, None);
    assert_eq!(
        rows[1].launch_outcome.as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_STARTED),
        "an outcome after a successful retry must reach the new decision"
    );
}

#[test]
fn allocation_wait_retries_redecide_when_router_inputs_change() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    install(&db, move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(chosen())
    });
    let task = chore(&db, "wait-redecide");
    let id = create_ready_chore_execution(&db, task.id.clone()).id;
    db.flush_route_shadow();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    let reset = boss_engine_utils::epoch_time::now_epoch_secs() + 3_600;
    db.record_driver_exhaustion(
        "claude",
        "another_execution",
        &boss_engine_driver::ProviderLimitSignal {
            kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
            provider_message: "429: quota exhausted".into(),
            reset_epoch_s: Some(reset),
            retry_after_secs: None,
        },
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    db.flush_route_shadow();
    let after_wait = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        after_wait >= 1,
        "parking in an allocation wait must have a shadow decision"
    );

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET effort_level = 'large' WHERE id = ?1", [&task.id])
        .unwrap();
    // A parked quota wait keeps `dispatch_not_before` in the future, so a later
    // claim does not enter refresh. Launch composition and the exhaustion sweep
    // re-evaluate through refresh while the wait holds.
    assert!(
        db.refresh_execution_driver_decision(&id)
            .unwrap_err()
            .is::<crate::DriverAllocationWait>()
    );
    db.flush_route_shadow();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        after_wait + 1,
        "an input change while waiting must record a new shadow decision"
    );

    assert!(
        db.refresh_execution_driver_decision(&id)
            .unwrap_err()
            .is::<crate::DriverAllocationWait>()
    );
    db.flush_route_shadow();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        after_wait + 1,
        "an unchanged wait retry must not invoke the shadow router"
    );
}

#[test]
fn repeated_claim_retries_and_unchanged_refresh_do_not_rerun_shadow_router() {
    let db = WorkDb::open_in_memory().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    install(&db, move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(chosen())
    });
    let task = chore(&db, "retry-loop");
    let id = create_ready_chore_execution(&db, task.id).id;
    db.flush_route_shadow();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Simulate the scheduler's claim/defer/release retry loop.
    for _ in 0..20 {
        let claim = db.claim_execution_for_dispatch(&id).unwrap();
        assert_eq!(claim, DispatchClaimOutcome::Won);
        let _ = db.refresh_execution_driver_decision(&id).unwrap();
        db.release_dispatch_claim(&id).unwrap();
    }
    db.flush_route_shadow();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "unchanged claim/refresh retries must not invoke the shadow router"
    );
    assert_eq!(db.list_route_decisions_for_execution(&id).unwrap().len(), 1);

    // A real change to the legacy decision triggers a new shadow evaluation.
    let current_driver = db
        .get_execution_driver_decision(&id)
        .unwrap()
        .and_then(|d| d.driver)
        .unwrap();
    let mut split = boss_protocol::DriverTrafficSplit {
        claude: 50,
        codex: 50,
        grok: 0,
        agy: 0,
        agy_3p: 0,
        kiro: 0,
        bedrock: 0,
        openrouter: 0,
    };
    if current_driver == "claude" {
        split.claude = 0;
        split.codex = 100;
    } else {
        split.claude = 100;
        split.codex = 0;
    }
    db.set_driver_traffic_split(split).unwrap();
    let _ = db.refresh_execution_driver_decision(&id).unwrap();
    db.flush_route_shadow();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a changed legacy decision must trigger a new shadow evaluation"
    );
}

#[test]
fn pending_marks_coalesce_duplicates_and_record_drops_when_full() {
    let db = WorkDb::open_in_memory().unwrap();
    // Created before the router is installed, so nothing has marked it yet.
    let victim_id = create(&db, &chore(&db, "victim").id, ExecutionKind::ChoreImplementation);
    let (started_tx, started_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let started_tx = Mutex::new(Some(started_tx));
    let release_rx = Mutex::new(release_rx);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    install(&db, move |_| {
        if let Some(tx) = started_tx.lock().unwrap().take() {
            let _ = tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(chosen())
    });

    let blocker = chore(&db, "blocker");
    let blocker_id = create(&db, &blocker.id, ExecutionKind::ChoreImplementation);
    // Wait until the worker is blocked inside the first call.
    started_rx.recv().unwrap();

    // Repeated marks for the same execution coalesce without dropping.
    let conn = db.connect().unwrap();
    for _ in 0..(MAX_PENDING_DECISIONS * 2) {
        mark_decision(&conn, &blocker_id);
    }
    // Fill the remaining slots with distinct execution ids, then overflow by 25.
    let overflow = 25_usize;
    let remaining_slots = MAX_PENDING_DECISIONS - 1;
    for i in 0..(remaining_slots + overflow) {
        mark_decision(&conn, &format!("exec_overflow_{i}"));
    }
    mark_decision_if_inputs_changed(&conn, &victim_id);
    drop(conn);

    // Release the worker and flush so all queued marks and drop accounting settle.
    release_tx.send(()).unwrap();
    db.flush_route_shadow();

    assert_eq!(
        db.persona_metrics.counter_value("router_shadow_marks_dropped"),
        Some(overflow as u64 + 1),
        "dropped decision marks must be recorded in the counter"
    );
    // Only the initial blocker call plus its coalesced repeat actually exist in DB.
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(shadow_rows(&db, &victim_id).is_empty());

    mark_decision_if_inputs_changed(&db.connect().unwrap(), &victim_id);
    assert_eq!(
        shadow_rows(&db, &victim_id).len(),
        1,
        "an unchanged retry must mark a dropped decision again"
    );
}

#[test]
fn dropped_decision_discards_next_outcome_until_new_decision_is_accepted() {
    let db = WorkDb::open_in_memory().unwrap();
    let (started_tx, started_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let started_tx = Mutex::new(Some(started_tx));
    let release_rx = Mutex::new(release_rx);
    install(&db, move |_| {
        if let Some(tx) = started_tx.lock().unwrap().take() {
            let _ = tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }
        Ok(chosen())
    });

    let blocker = chore(&db, "drop-blocker");
    let blocker_id = create(&db, &blocker.id, ExecutionKind::ChoreImplementation);
    started_rx.recv().unwrap();

    let victim = chore(&db, "drop-victim");
    let victim_id = create(&db, &victim.id, ExecutionKind::ChoreImplementation);
    // The worker is blocked on the blocker, so the victim decision stays pending; fill the queue directly.
    let conn = db.connect().unwrap();
    // Fill decision slots up to MAX_PENDING_DECISIONS with distinct ids.
    // victim_id already occupies 1 pending decision slot from create().
    for i in 0..(MAX_PENDING_DECISIONS - 1) {
        mark_decision(&conn, &format!("exec_fill_{i}"));
    }
    // Insert a separate tracked id that will be dropped because queue is full.
    let dropped_id = "exec_dropped_with_outcome";
    mark_decision(&conn, dropped_id);
    // Its next outcome must be discarded and counted.
    mark_launch_outcome(&conn, dropped_id, ROUTE_LAUNCH_OUTCOME_STARTED);
    drop(conn);

    release_tx.send(()).unwrap();
    db.flush_route_shadow();

    // 1 dropped decision + 1 discarded outcome = 2.
    assert_eq!(
        db.persona_metrics.counter_value("router_shadow_marks_dropped"),
        Some(2),
        "dropped decision and its discarded outcome must both be counted"
    );

    // Ensure victim's legitimate decision and outcome were unaffected.
    assert_eq!(shadow_rows(&db, &victim_id).len(), 1);
    db.note_route_launch_outcome(&victim_id, ROUTE_LAUNCH_OUTCOME_STARTED);
    assert_eq!(
        shadow_rows(&db, &victim_id)[0].launch_outcome.as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_STARTED)
    );
    let _ = blocker_id;
}

#[test]
fn retry_after_failed_start_gets_a_fresh_shadow_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |_| Ok(chosen()));
    let task = chore(&db, "retry-after-fail");
    let id = create_ready_chore_execution(&db, task.id).id;
    assert_eq!(shadow_rows(&db, &id).len(), 1);

    let outcome = db
        .record_pre_start_failure(
            &id,
            "agent-1",
            None,
            "transient spawn failed",
            &[Duration::from_secs(1)],
        )
        .unwrap();
    assert!(matches!(outcome.2, PreStartFailureOutcome::Retry { .. }));

    // Clear the backoff deadline so the execution can be claimed again.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_not_before = '0' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let claim = db.claim_execution_for_dispatch(&id).unwrap();
    assert_eq!(claim, DispatchClaimOutcome::Won);
    db.note_route_launch_outcome(&id, ROUTE_LAUNCH_OUTCOME_STARTED);

    let rows = shadow_rows(&db, &id);
    assert_eq!(rows.len(), 2, "retried attempt must get its own shadow decision row");
    assert_eq!(
        rows[0].launch_outcome.as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF),
        "first attempt remains recorded as failed_before_brief"
    );
    assert_eq!(
        rows[1].launch_outcome.as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_STARTED),
        "second attempt is recorded as started"
    );
}

#[test]
fn same_driver_model_or_effort_change_triggers_shadow_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    install(&db, move |request| {
        sink.lock().unwrap().push(request.clone());
        Ok(ShadowRoute::builder()
            .policy_digest("v1:test")
            .work_class("implementation")
            .band("start")
            .tier("standard")
            .chosen_driver("codex")
            .maybe_chosen_model(request.pinned_model.clone())
            .maybe_chosen_effort(request.effort_level.map(|e| e.to_string()))
            .basis("weighted")
            .decision_json(serde_json::json!({}))
            .build())
    });
    let task = chore(&db, "model-effort-change");
    let id = create_ready_chore_execution(&db, task.id.clone()).id;
    db.flush_route_shadow();
    let initial_legacy = legacy_row(&db, &id);
    assert_eq!(shadow_rows(&db, &id).len(), 1);

    // Change effort and model override without changing the legacy driver.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET effort_level = 'large', model_override = 'opus' WHERE id = ?1",
            [&task.id],
        )
        .unwrap();
    let _ = db.refresh_execution_driver_decision(&id).unwrap();
    db.flush_route_shadow();

    assert_eq!(legacy_row(&db, &id), initial_legacy, "legacy driver unchanged");
    let rows = shadow_rows(&db, &id);
    assert_eq!(rows.len(), 2, "changed model/effort must trigger a new shadow decision");
    assert_eq!(rows[1].chosen_model.as_deref(), Some("opus"));
    assert_eq!(rows[1].chosen_effort.as_deref(), Some("large"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen[1].effort_level, Some(EffortLevel::Large));
    assert_eq!(seen[1].pinned_model.as_deref(), Some("opus"));
}

#[test]
fn fleet_capacity_change_triggers_shadow_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    struct CapacityRouter(Arc<Mutex<Vec<(String, usize)>>>);
    impl ShadowRouter for CapacityRouter {
        fn route(&self, fleet: &RouterFleetInputs, request: &ShadowRouteRequest, _: i64) -> Result<ShadowRoute> {
            let live = fleet.live.len();
            self.0.lock().unwrap().push((request.execution_id.clone(), live));
            Ok(ShadowRoute::builder()
                .policy_digest("v1:test")
                .work_class("implementation")
                .band("start")
                .tier("standard")
                .chosen_driver(if live > 0 { "claude" } else { "codex" })
                .basis("weighted")
                .decision_json(serde_json::json!({}))
                .build())
        }
    }
    db.install_shadow_router(Arc::new(CapacityRouter(sink))).unwrap();

    let task = chore(&db, "capacity-change");
    let id = create_ready_chore_execution(&db, task.id).id;
    db.flush_route_shadow();
    let initial_legacy = legacy_row(&db, &id);
    assert_eq!(shadow_rows(&db, &id).len(), 1);
    assert_eq!(seen.lock().unwrap()[0], (id.clone(), 0));

    // Another execution starts running, changing fleet capacity while the
    // waiting execution's legacy driver decision stays identical.
    let holder = create(&db, &chore(&db, "cap-holder").id, ExecutionKind::ChoreImplementation);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running', driver = 'codex' WHERE id = ?1",
            [&holder],
        )
        .unwrap();
    let _ = db.refresh_execution_driver_decision(&id).unwrap();
    db.flush_route_shadow();

    assert_eq!(legacy_row(&db, &id), initial_legacy, "legacy driver unchanged");
    let rows = shadow_rows(&db, &id);
    assert_eq!(
        rows.len(),
        2,
        "fleet capacity change must trigger a new shadow decision"
    );
    assert_eq!(rows[0].chosen_driver.as_deref(), Some("codex"));
    assert_eq!(rows[1].chosen_driver.as_deref(), Some("claude"));
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.last().unwrap(),
        &(id, 1),
        "re-evaluated shadow decision must observe the new live run"
    );
}

#[test]
fn a_launch_only_cli_refusal_triggers_shadow_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    db.install_shadow_router(Arc::new(RefusalRouter)).unwrap();
    let task = chore(&db, "launch-refusal");
    let id = create_ready_chore_execution(&db, task.id).id;
    assert_eq!(shadow_rows(&db, &id).len(), 1);
    let initial_legacy = legacy_row(&db, &id);

    assert!(db.record_launch_only_cli_refusal("kiro", &launch_refusal()).unwrap());
    assert_eq!(db.claim_execution_for_dispatch(&id).unwrap(), DispatchClaimOutcome::Won);

    assert_eq!(shadow_rows(&db, &id).len(), 2);
    assert_eq!(legacy_row(&db, &id), initial_legacy, "legacy driver unchanged");
    assert_eq!(shadow_rows(&db, &id)[1].chosen_driver.as_deref(), Some("claude"));
}

#[test]
fn an_expired_hold_changes_the_fleet_signature() {
    let db = WorkDb::open_in_memory().unwrap();
    db.record_launch_only_cli_refusal("kiro", &launch_refusal()).unwrap();
    let conn = db.connect().unwrap();
    let now = now_epoch_secs();
    let held = router_fleet_signature_conn(&conn, now, None).unwrap();
    assert_eq!(held, router_fleet_signature_conn(&conn, now + 1, None).unwrap());
    let thirty_days_on = now + 30 * 86_400;
    assert_ne!(held, router_fleet_signature_conn(&conn, thirty_days_on, None).unwrap());
}

#[test]
fn preparing_probe_hold_keeps_fleet_signature_stable_across_renewal() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let product = create_test_product_named(&db, "product-probe-signature");
    let task = create_test_chore_manual(&db, product.id.clone(), "probe signature");
    let execution = create_ready_chore_execution(&db, task.id);
    let other_task = create_test_chore_manual(&db, product.id, "other probe");
    let other = create_ready_chore_execution(&db, other_task.id);
    let now = now_epoch_secs();
    {
        let conn = db.connect().unwrap();
        crate::driver_exhaustion::record_exhaustion(
            &conn,
            "agy",
            "failed",
            &boss_engine_driver::ProviderLimitSignal {
                kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
                provider_message: "429: quota exhausted".into(),
                reset_epoch_s: None,
                retry_after_secs: None,
            },
            now,
        )
        .unwrap();
        conn.execute(
            "UPDATE metadata SET value = json_set(
                value,
                '$.agy.until_epoch_s', ?1,
                '$.agy.probe_execution_id', ?2
             ) WHERE key = 'driver_exhaustion'",
            rusqlite::params![now + DRIVER_PROBE_HOLD_SECS, execution.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'claimed' WHERE id IN (?1, ?2)",
            rusqlite::params![execution.id, other.id],
        )
        .unwrap();
    }
    let conn = db.connect().unwrap();
    let signature = |at| router_fleet_signature_conn(&conn, at, None).unwrap();
    let held = signature(now);
    assert_eq!(signature(now + 1), held, "consecutive seconds must share a signature");
    assert_eq!(
        signature(now + DRIVER_PROBE_HOLD_SECS),
        held,
        "the renewal boundary must not change the signature"
    );
    assert_eq!(signature(now + DRIVER_PROBE_HOLD_SECS + 1), held);
    assert_eq!(signature(now + 2 * DRIVER_PROBE_HOLD_SECS), held);

    // A real reported reset and a change of probe owner remain visible.
    conn.execute(
        "UPDATE metadata SET value = json_set(
            value,
            '$.agy.reset_reported', json('true'),
            '$.agy.until_epoch_s', ?1
         ) WHERE key = 'driver_exhaustion'",
        rusqlite::params![now + 3_600],
    )
    .unwrap();
    assert_ne!(signature(now), held);
    conn.execute(
        "UPDATE metadata SET value = json_set(
            value,
            '$.agy.reset_reported', json('false'),
            '$.agy.until_epoch_s', ?1,
            '$.agy.probe_execution_id', ?2
         ) WHERE key = 'driver_exhaustion'",
        rusqlite::params![now + DRIVER_PROBE_HOLD_SECS, other.id],
    )
    .unwrap();
    assert_ne!(signature(now), held);
}

#[test]
fn a_family_input_change_triggers_shadow_decision_for_a_revision() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |request| {
        Ok(chosen_as(request.family_first_driver.as_deref().unwrap_or("claude")))
    });
    let root = chore(&db, "family-root");
    let revision = chore(&db, "family-revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
            [&revision.id, &root.id],
        )
        .unwrap();
    let id = create(&db, &revision.id, ExecutionKind::RevisionImplementation);
    assert_eq!(shadow_rows(&db, &id).len(), 1);

    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_family_outcomes (work_item_id, opened_at, first_driver)
             VALUES (?1, '1', 'codex')",
            [&root.id],
        )
        .unwrap();
    mark_decision_if_inputs_changed(&db.connect().unwrap(), &id);

    assert_eq!(shadow_rows(&db, &id).len(), 2);
}

#[test]
fn bedrock_probe_progress_does_not_rerun_shadow_router() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_bedrock_concurrency_config(crate::kiro_concurrency::BedrockConcurrencyConfig {
        max_limit: 2,
        ..Default::default()
    })
    .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    install(&db, move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(chosen())
    });
    let task = chore(&db, "bedrock-probe");
    let id = create_ready_chore_execution(&db, task.id).id;
    let cycle = || {
        assert_eq!(db.claim_execution_for_dispatch(&id).unwrap(), DispatchClaimOutcome::Won);
        db.release_dispatch_claim(&id).unwrap();
        db.flush_route_shadow();
    };
    let bedrock = || {
        crate::kiro_concurrency::bedrock_limit_status(&db.connect().unwrap())
            .unwrap()
            .unwrap()
    };
    cycle();
    let before = bedrock();

    db.observe_bedrock_throttle(
        &crate::kiro_concurrency::BedrockActivitySample::builder()
            .active_occupancy(before.limit)
            .active_ms(60_000)
            .admitted_requests(10)
            .build(),
        now_epoch_secs(),
    )
    .unwrap();
    let after = bedrock();
    assert_eq!(after.limit, before.limit);
    assert_ne!(after.progress_line, before.progress_line);
    cycle();

    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn a_mark_made_while_switched_off_does_not_suppress_the_next_one() {
    let db = WorkDb::open_in_memory().unwrap();
    install(&db, |request| {
        Ok(chosen_as(if request.effort_level.is_some() {
            "claude"
        } else {
            "codex"
        }))
    });
    let task = chore(&db, "switched-off");
    let id = create_ready_chore_execution(&db, task.id.clone()).id;
    assert_eq!(shadow_rows(&db, &id).len(), 1);

    db.set_router_flags([(ROUTER_SHADOW_FLAG, false)]).unwrap();
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET effort_level = 'large' WHERE id = ?1", [&task.id])
        .unwrap();
    mark_decision(&conn, &id);
    drop(conn);
    db.flush_route_shadow();
    db.set_router_flags([(ROUTER_SHADOW_FLAG, true)]).unwrap();
    mark_decision_if_inputs_changed(&db.connect().unwrap(), &id);

    assert_eq!(shadow_rows(&db, &id).len(), 2);
}

fn launch_refusal() -> anyhow::Error {
    anyhow::anyhow!(
        "PromptNotDelivered: configuration integrity check failed before brief delivery: unsupported Kiro/KAS version\n\
         BOSS_KIRO_LAUNCH_REFUSAL={{\"kind\": \"unsupported_agent_server_version\", \"observed\": \"KiroCLI/3.8.1 KAS/0.1.0\"}}"
    )
}
