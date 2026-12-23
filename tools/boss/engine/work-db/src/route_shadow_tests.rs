use std::sync::mpsc::Sender;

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
