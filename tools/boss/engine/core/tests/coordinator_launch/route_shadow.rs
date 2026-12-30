//! Shadow routing across a whole launch: the legacy outcome is the same with
//! the flag on and off, and the coordinator records how each launch ended.

use super::helpers::*;
use boss_feature_flags::ROUTER_SHADOW_FLAG;
use boss_work_db::{
    ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF, ROUTE_LAUNCH_OUTCOME_STARTED, RouterFleetInputs, ShadowRoute,
    ShadowRouteRequest, ShadowRouter,
};

struct FixedRouter;

impl ShadowRouter for FixedRouter {
    fn route(&self, _: &RouterFleetInputs, _: &ShadowRouteRequest, _: i64) -> anyhow::Result<ShadowRoute> {
        Ok(ShadowRoute::builder()
            .policy_digest("v1:test")
            .work_class("implementation")
            .band("start")
            .tier("standard")
            .chosen_driver("codex")
            .basis("weighted")
            .decision_json(serde_json::json!({}))
            .build())
    }
}

/// What a launch left behind: the legacy driver, and the shadow outcomes.
#[derive(Debug)]
struct Launched {
    legacy: String,
    shadow_outcomes: Vec<Option<String>>,
}

/// Launch one chore through the coordinator and wait for the runner's result
/// to be stored.
async fn launch(shadow: bool, fail: bool) -> Launched {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.set_router_flags([(ROUTER_SHADOW_FLAG, shadow)]).unwrap();
    db.install_shadow_router(Arc::new(FixedRouter)).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();

    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default().with_real_workspace(dir.path())),
        Arc::new(FakeExecutionRunner {
            fail,
            ..FakeExecutionRunner::default()
        }),
    ));
    coordinator.kick();

    let expected_status = if fail {
        ExecutionStatus::Failed
    } else {
        ExecutionStatus::Running
    };
    let settled = || {
        db.flush_route_shadow();
        let status = db.get_execution(&execution_id).unwrap().status;
        let rows = db.list_route_decisions_for_execution(&execution_id).unwrap();
        let reported = !shadow || rows.last().is_some_and(|row| row.launch_outcome.is_some());
        (status == expected_status && reported).then_some(rows)
    };
    let rows = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if let Some(rows) = settled() {
                break rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "launch did not settle: {:?} {:?}",
            db.get_execution(&execution_id).unwrap(),
            db.list_route_decisions_for_execution(&execution_id).unwrap(),
        )
    });

    Launched {
        legacy: format!("{:?}", db.get_execution_driver_decision(&execution_id).unwrap()),
        shadow_outcomes: rows.into_iter().map(|row| row.launch_outcome).collect(),
    }
}

async fn assert_launch_outcome(fail: bool, outcome: &str) {
    let on = launch(true, fail).await;
    let off = launch(false, fail).await;
    assert_eq!(on.legacy, off.legacy);
    assert_eq!(off.shadow_outcomes, Vec::<Option<String>>::new());
    assert_eq!(on.shadow_outcomes.last(), Some(&Some(outcome.to_owned())), "{on:?}");
}

#[tokio::test]
async fn a_started_launch_is_recorded_on_the_shadow_decision() {
    assert_launch_outcome(false, ROUTE_LAUNCH_OUTCOME_STARTED).await;
}

#[tokio::test]
async fn a_failed_launch_is_recorded_on_the_shadow_decision() {
    assert_launch_outcome(true, ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF).await;
}
