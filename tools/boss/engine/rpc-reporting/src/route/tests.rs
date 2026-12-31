use super::*;
use crate::tests::{make_session_sink, test_services};
use boss_protocol::{
    DriverQuotaEntry, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow, DriverTrafficSplit,
    RouteDecisionFilter,
};
use boss_work_db::RecordRouteDecisionInput;

fn seed_execution(db: &WorkDb, id: &str, driver: &str, status: &str, started: i64) {
    db.connect().unwrap().execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at, driver)
         VALUES (?1, 'task_route', 'chore_implementation', ?2, 'https://github.com/org/repo', ?3, ?3, ?4)",
        rusqlite::params![id, status, started.to_string(), driver],
    ).unwrap();
}

async fn reply(state: &Arc<TestServices>, request: FrontendRequest) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .services(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("route-session")
        .request_id("route-request")
        .build();
    match request {
        r @ FrontendRequest::GetExecutionRouteDecisions { .. } => {
            boss_rpc_handler_context::respond(ctx, r.try_into().unwrap(), execution_decisions).await;
        }
        r @ FrontendRequest::GetRouterState => {
            boss_rpc_handler_context::respond(ctx, r.try_into().unwrap(), router_state).await;
        }
        r @ FrontendRequest::ListRouteDecisions { .. } => {
            boss_rpc_handler_context::respond(ctx, r.try_into().unwrap(), list_decisions).await;
        }
        _ => unreachable!("routing tests only send routing requests"),
    }
    sink.close();
    let envelope = sink.next().await.expect("one response");
    assert_eq!(envelope.request_id.as_deref(), Some("route-request"));
    assert!(sink.next().await.is_none());
    envelope.payload
}

#[tokio::test]
async fn filters_select_stored_decisions_and_limits_keep_newest_first() {
    let (state, _dir) = test_services();
    seed_execution(&state.work_db, "exec_one", "codex", "completed", 1);
    let base = RecordRouteDecisionInput::builder()
        .execution_id("exec_one")
        .decided_at(100)
        .mode("shadow")
        .policy_digest("v1:test")
        .work_class("revision_ci")
        .band("finish")
        .tier("standard")
        .chosen_driver("codex")
        .basis("weighted")
        .snapshot_json("{}")
        .build();
    let first = state.work_db.record_route_decision(&base).unwrap().id();
    let mut other = base.clone();
    other.decided_at = 200;
    other.chosen_driver = Some("claude".into());
    other.work_class = "implementation".into();
    other.basis = "pin".into();
    other.mode = "enforce".into();
    let second = state.work_db.record_route_decision(&other).unwrap().id();
    for filter in [
        RouteDecisionFilter::builder().driver("codex").build(),
        RouteDecisionFilter::builder().work_class("revision_ci").build(),
        RouteDecisionFilter::builder().basis("weighted").build(),
        RouteDecisionFilter::builder().mode("shadow").build(),
        RouteDecisionFilter::builder()
            .since_epoch_s(100)
            .until_epoch_s(100)
            .build(),
        RouteDecisionFilter::builder()
            .driver("codex")
            .work_class("revision_ci")
            .basis("weighted")
            .mode("shadow")
            .since_epoch_s(100)
            .until_epoch_s(100)
            .build(),
    ] {
        let FrontendEvent::RouteDecisions { decisions } =
            reply(&state, FrontendRequest::ListRouteDecisions { filter }).await
        else {
            panic!("wrong result")
        };
        assert_eq!(decisions.iter().map(|row| row.id).collect::<Vec<_>>(), vec![first]);
    }
    for (limit, expected) in [(None, vec![second, first]), (Some(1), vec![second]), (Some(0), vec![])] {
        let FrontendEvent::RouteDecisions { decisions } = reply(
            &state,
            FrontendRequest::ListRouteDecisions {
                filter: RouteDecisionFilter::builder().maybe_limit(limit).build(),
            },
        )
        .await
        else {
            panic!("wrong result")
        };
        assert_eq!(decisions.iter().map(|row| row.id).collect::<Vec<_>>(), expected);
    }
    for filter in [
        RouteDecisionFilter::builder()
            .since_epoch_s(200)
            .until_epoch_s(100)
            .build(),
        RouteDecisionFilter::builder().limit(10_001).build(),
    ] {
        assert!(matches!(
            reply(&state, FrontendRequest::ListRouteDecisions { filter }).await,
            FrontendEvent::WorkError { .. }
        ));
    }
}

#[tokio::test]
async fn execution_history_is_scoped_ordered_and_keeps_expired_summaries() {
    let (state, _dir) = test_services();
    for id in ["exec_one", "exec_two", "exec_empty"] {
        seed_execution(&state.work_db, id, "codex", "completed", 1);
    }
    let mut input = RecordRouteDecisionInput::builder()
        .execution_id("exec_one")
        .decided_at(100)
        .mode("shadow")
        .policy_digest("v1:test")
        .work_class("implementation")
        .band("start")
        .tier("standard")
        .basis("wait")
        .wait_reason("quota held")
        .next_eligible_at(200)
        .snapshot_json("{\"candidates\":[]}")
        .build();
    let first = state.work_db.record_route_decision(&input).unwrap().id();
    input.decided_at = 200;
    input.basis = "weighted".into();
    input.chosen_driver = Some("codex".into());
    input.wait_reason = None;
    input.next_eligible_at = None;
    let second = state.work_db.record_route_decision(&input).unwrap().id();
    input.execution_id = "exec_two".into();
    state.work_db.record_route_decision(&input).unwrap();
    state.work_db.clear_route_decision_snapshots_before(200).unwrap();
    let FrontendEvent::ExecutionRouteDecisions {
        execution_id,
        decisions,
    } = reply(
        &state,
        FrontendRequest::GetExecutionRouteDecisions {
            execution_id: "exec_one".into(),
        },
    )
    .await
    else {
        panic!("wrong result")
    };
    assert_eq!(execution_id, "exec_one");
    assert_eq!(
        decisions.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![first, second]
    );
    assert_eq!(decisions[0].wait_reason.as_deref(), Some("quota held"));
    assert_eq!(decisions[0].snapshot_json, None);
    assert_eq!(decisions[1].snapshot_json.as_deref(), Some("{\"candidates\":[]}"));
    assert!(matches!(reply(&state, FrontendRequest::GetExecutionRouteDecisions {
        execution_id: "exec_empty".into() }).await,
        FrontendEvent::ExecutionRouteDecisions { decisions, .. } if decisions.is_empty()));
    assert!(matches!(
        reply(
            &state,
            FrontendRequest::GetExecutionRouteDecisions {
                execution_id: "missing".into()
            }
        )
        .await,
        FrontendEvent::WorkError { .. }
    ));
}

#[tokio::test]
async fn state_reports_stored_windows_running_workers_caps_and_policy_dependencies() {
    let (state, _dir) = test_services();
    let db = &state.work_db;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    seed_execution(db, "exec_live", "claude", "running", now - 100);
    seed_execution(db, "exec_bedrock", "bedrock", "running", now - 100);
    db.driver_quota_insert(&DriverQuotaEntry {
        driver: "claude".into(),
        observed_at_epoch_s: now,
        outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
            vec![
                DriverQuotaLimit::builder()
                    .id("five-hour")
                    .label("Five hour")
                    .applies_to_dispatch(true)
                    .used_percent(20.0)
                    .window(DriverQuotaWindow::Other { minutes: 300 })
                    .resets_at_epoch_s(now + 3_600)
                    .source("fixture")
                    .build(),
            ],
            0,
        )),
    })
    .unwrap();
    let FrontendEvent::RouterState { report } = reply(&state, FrontendRequest::GetRouterState).await else {
        panic!("wrong result")
    };
    assert!(report.generated_at_epoch_s >= now);
    assert!(!report.policy_digest.is_empty());
    let driver = |slug: &str| report.drivers.iter().find(|row| row.driver == slug).unwrap();
    let claude = driver("claude");
    assert!(claude.enabled);
    assert_eq!(claude.health, "healthy");
    assert_eq!(claude.running_workers, 1);
    assert_eq!(claude.band, "open");
    assert!(claude.sustainable_workers_milli.is_some_and(|value| value > 1_000));
    let window = &claude.allowances[0].windows[0];
    assert_eq!(window.used_bps, 2_000);
    assert_eq!(window.resets_at_epoch_s, Some(now + 3_600));
    assert_eq!(window.burn_bps_per_worker_hour, Some(815));
    assert_eq!(window.burn_source, "prior");
    let codex = driver("codex");
    assert!(!codex.enabled);
    assert_eq!(codex.sustainable_workers_milli, None);
    let bedrock = driver("bedrock");
    assert_eq!(bedrock.running_workers, 1);
    assert!(bedrock.concurrency.as_ref().is_some_and(|cap| cap.occupancy == 1));
    assert!(
        report
            .single_driver_classes
            .iter()
            .any(|row| row.work_class == "review_supervisor" && row.driver == "claude")
    );
}

#[tokio::test]
async fn shared_allowances_count_both_consumers_and_holds_remain_visible() {
    let (state, _dir) = test_services();
    let db = &state.work_db;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    seed_execution(db, "exec_native", "agy", "running", now - 100);
    seed_execution(db, "exec_third_party", "agy-3p", "running", now - 100);
    db.record_driver_cli_admission("kiro", Some("signed out")).unwrap();
    db.driver_quota_insert(&DriverQuotaEntry {
        driver: "agy".into(),
        observed_at_epoch_s: now,
        outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
            vec![
                DriverQuotaLimit::builder()
                    .id("weekly")
                    .label("Weekly")
                    .applies_to_dispatch(false)
                    .used_percent(40.0)
                    .window(DriverQuotaWindow::Weekly)
                    .resets_at_epoch_s(now + 86_400)
                    .source("fixture")
                    .build(),
            ],
            0,
        )),
    })
    .unwrap();
    let FrontendEvent::RouterState { report } = reply(&state, FrontendRequest::GetRouterState).await else {
        panic!("wrong result")
    };
    let driver = |slug: &str| report.drivers.iter().find(|row| row.driver == slug).unwrap();
    let native = &driver("agy").allowances[0];
    let third_party = driver("agy-3p");
    let shared = third_party
        .allowances
        .iter()
        .find(|row| row.allowance == "gemini")
        .unwrap();
    assert_eq!(shared, native);
    assert_eq!(shared.running_workers, 2);
    assert_eq!(shared.windows[0].used_bps, 4_000);
    // Its second, unobserved allowance must not look like unlimited capacity.
    assert_eq!(third_party.sustainable_workers_milli, None);
    let kiro = driver("kiro");
    assert_eq!(kiro.health, "held");
    assert_eq!(kiro.band, "held");
    assert!(kiro.holds.iter().any(|hold| hold.reason.contains("signed out")));
    assert!(
        db.list_route_decisions(&RouteDecisionFilter::default())
            .unwrap()
            .is_empty()
    );
}
