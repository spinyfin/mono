//! Dispatch, conditions, stuck-report, setting, and selected-product handlers.

use std::sync::Arc;

use boss_client_operator::settings_hosts::SettingsServiceImpl;
use boss_client_operator::work_catalog_service::WorkCatalogServiceImpl;
use boss_client_operator_test_support::{RuntimeExtension, TestRuntime};
use boss_protocol::{
    CoordinatorConfigStatus, CoordinatorsConfigSnapshot, DispatchFocusAction, DispatchFocusState, DispatchFocusTarget,
    DispatchFocusTargetKind, DispatchPauseScope, EngineHealthIssue, EngineHealthReport, FrontendEvent, FrontendRequest,
    SelectedProductState, StuckReport,
};
use boss_protocol_client_convert::{
    dispatch_focus_state_from_proto, dispatch_snapshot_from_proto, dispatch_state_from_proto,
    selected_product_from_proto, setting_set_from_proto, stuck_report_from_proto,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::settings_service_server::SettingsService;
use boss_protocol_client_operator::v1::work_catalog_service_server::WorkCatalogService;
use boss_work_db::WorkDb;
use tonic::{Code, Request, Status};

struct FixtureDispatch;

fn coordinators() -> CoordinatorsConfigSnapshot {
    let status = CoordinatorConfigStatus::builder()
        .model("opus")
        .effort("high")
        .configured_model("opus")
        .running(true)
        .build();
    CoordinatorsConfigSnapshot {
        interactive: status.clone(),
        background: status,
    }
}

fn running_dispatch() -> FrontendEvent {
    FrontendEvent::DispatchStateResult {
        paused: false,
        paused_since_epoch_s: None,
        reviews_exempt: false,
        reason: None,
        scope: None,
        origin: None,
    }
}

#[async_trait::async_trait]
impl RuntimeExtension for FixtureDispatch {
    fn live_metrics(&self) -> Vec<boss_protocol::MetricLiveEntry> {
        Vec::new()
    }

    fn reset_live_metrics(&self, _name: Option<&str>) -> (u64, u64) {
        (0, 0)
    }

    async fn run_retention_pass(
        &self,
        _target: boss_client_operator::RetentionPassTarget,
        _policy: Option<boss_client_operator::RetentionPassPolicy>,
        _dry_run: bool,
    ) -> Result<boss_client_operator::RetentionPassReport, Box<Status>> {
        Err(Box::new(Status::unimplemented("unused")))
    }

    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        Ok(match request {
            FrontendRequest::GetDispatchState => running_dispatch(),
            FrontendRequest::SetDispatchPaused { paused, reason, scope } => FrontendEvent::DispatchStateResult {
                paused,
                paused_since_epoch_s: paused.then_some(1_700_000_000),
                reviews_exempt: paused && scope != Some(DispatchPauseScope::AllSpawns),
                reason: if paused { reason } else { None },
                scope: paused.then_some(scope.unwrap_or(DispatchPauseScope::NewWork)),
                origin: paused.then(|| "operator".into()),
            },
            FrontendRequest::GetAutomationState => FrontendEvent::AutomationStateResult {
                paused: false,
                paused_since_epoch_s: None,
                reason: None,
            },
            FrontendRequest::SetAutomationPaused { paused, reason } => FrontendEvent::AutomationStateResult {
                paused,
                paused_since_epoch_s: paused.then_some(1_700_000_100),
                reason: if paused { reason } else { None },
            },
            FrontendRequest::GetEngineHealth => FrontendEvent::EngineHealthResult {
                report: EngineHealthReport::builder()
                    .anthropic_api_key_present(true)
                    .dispatch_paused(false)
                    .automation_paused(false)
                    .issues(vec![EngineHealthIssue {
                        kind: "driver_quota_exhausted".into(),
                        severity: "error".into(),
                        title: "Quota".into(),
                        body: "Wait".into(),
                    }])
                    .build(),
            },
            FrontendRequest::GetDispatchFocus => FrontendEvent::DispatchFocusResult {
                focus: DispatchFocusState {
                    active: false,
                    targets: Vec::new(),
                    held_count: 0,
                    restore_error: None,
                },
            },
            FrontendRequest::UpdateDispatchFocus { action, targets } => FrontendEvent::DispatchFocusResult {
                focus: DispatchFocusState {
                    active: action != DispatchFocusAction::Clear && !targets.is_empty(),
                    targets: targets
                        .into_iter()
                        .map(|id| DispatchFocusTarget {
                            kind: DispatchFocusTargetKind::Project,
                            id,
                            short_id: None,
                            name: "Focus".into(),
                        })
                        .collect(),
                    held_count: 2,
                    restore_error: None,
                },
            },
            FrontendRequest::GetEnginePoolConfig => FrontendEvent::EnginePoolConfig {
                worker_slots: 32,
                automation_slots: 8,
                review_slots: 16,
                coordinator_model: "opus".into(),
                coordinator_effort: Some("high".into()),
                coordinators: Some(coordinators()),
            },
            FrontendRequest::GetDispatchConcurrency => FrontendEvent::DispatchConcurrencyResult {
                limit: 4,
                max: 32,
                clamped_from: None,
            },
            FrontendRequest::SetDispatchConcurrency { limit } => FrontendEvent::DispatchConcurrencyResult {
                limit: limit.min(32),
                max: 32,
                clamped_from: (limit > 32).then_some(limit),
            },
            FrontendRequest::GetConditions => FrontendEvent::ConditionsResult {
                enabled: true,
                conditions: Vec::new(),
            },
            FrontendRequest::GetStuckReport {
                minimum_age_secs,
                entered_since_epoch_s,
            } => FrontendEvent::StuckReport {
                report: StuckReport::builder()
                    .generated_at_epoch_s(20)
                    .minimum_age_secs(minimum_age_secs)
                    .maybe_since_epoch_s(entered_since_epoch_s)
                    .rows(Vec::new())
                    .questions_filed(0)
                    .unconverted_declared_blockers(0)
                    .build(),
            },
            FrontendRequest::SetSetting {
                key,
                enabled,
                value,
                int_value,
            } => FrontendEvent::SettingSet {
                key,
                enabled: enabled.unwrap_or(false),
                value,
                int_value,
                coordinators: None,
            },
            FrontendRequest::GetSelectedProduct => FrontendEvent::SelectedProductResult {
                state: SelectedProductState::Selected {
                    product_id: "prod_1".into(),
                    name: "Boss".into(),
                    slug: "boss".into(),
                    reported_at: "2026-12-28T00:00:00Z".into(),
                },
            },
            other => {
                return Err(Box::new(Status::unimplemented(format!("unexpected {other:?}"))));
            }
        })
    }
}

struct ErrorDispatch;

#[async_trait::async_trait]
impl RuntimeExtension for ErrorDispatch {
    fn live_metrics(&self) -> Vec<boss_protocol::MetricLiveEntry> {
        Vec::new()
    }
    fn reset_live_metrics(&self, _name: Option<&str>) -> (u64, u64) {
        (0, 0)
    }
    async fn run_retention_pass(
        &self,
        _target: boss_client_operator::RetentionPassTarget,
        _policy: Option<boss_client_operator::RetentionPassPolicy>,
        _dry_run: bool,
    ) -> Result<boss_client_operator::RetentionPassReport, Box<Status>> {
        Err(Box::new(Status::unimplemented("unused")))
    }
    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        Ok(match request {
            FrontendRequest::GetDispatchFocus => FrontendEvent::WorkError {
                message: "focus unavailable".into(),
            },
            FrontendRequest::GetEnginePoolConfig => FrontendEvent::Error {
                message: "pool config missing".into(),
            },
            FrontendRequest::SetDispatchPaused { .. } => FrontendEvent::WorkError {
                message: "cannot pause".into(),
            },
            other => FixtureDispatch.dispatch_local_request(None, other).await?,
        })
    }
}

fn service(extension: Arc<dyn RuntimeExtension>) -> (tempfile::TempDir, SettingsServiceImpl, WorkCatalogServiceImpl) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let runtime = Arc::new(TestRuntime::new(db).with_extension(extension));
    (
        dir,
        SettingsServiceImpl::new(runtime.clone()),
        WorkCatalogServiceImpl::new(runtime),
    )
}

#[tokio::test]
async fn get_dispatch_state_composes_required_reads_and_optional_focus() {
    let (_dir, settings, _) = service(Arc::new(FixtureDispatch));
    let snapshot = dispatch_snapshot_from_proto(
        settings
            .get_dispatch_state(Request::new(proto::GetDispatchStateRequest {}))
            .await
            .unwrap()
            .into_inner(),
    )
    .unwrap();
    assert!(!snapshot.dispatch.paused);
    assert!(!snapshot.automation.paused);
    assert_eq!(snapshot.issues[0].kind, "driver_quota_exhausted");
    assert_eq!(snapshot.focus.unwrap().held_count, 0);
    assert!(snapshot.focus_error.is_none());
    assert!(snapshot.coordinators.is_some());
    assert!(snapshot.coordinators_error.is_none());
}

#[tokio::test]
async fn get_dispatch_state_records_focus_and_coordinator_errors() {
    let (_dir, settings, _) = service(Arc::new(ErrorDispatch));
    let snapshot = dispatch_snapshot_from_proto(
        settings
            .get_dispatch_state(Request::new(proto::GetDispatchStateRequest {}))
            .await
            .unwrap()
            .into_inner(),
    )
    .unwrap();
    assert_eq!(snapshot.focus_error.as_deref(), Some("focus unavailable"));
    assert_eq!(snapshot.coordinators_error.as_deref(), Some("pool config missing"));
}

#[tokio::test]
async fn set_dispatch_paused_echoes_all_spawns_and_maps_work_error() {
    let (_dir, settings, _) = service(Arc::new(FixtureDispatch));
    let paused = dispatch_state_from_proto(
        settings
            .set_dispatch_paused(Request::new(proto::SetDispatchPausedRequest {
                paused: true,
                reason: Some("spawn path".into()),
                scope: Some(proto::DispatchPauseScope::AllSpawns as i32),
            }))
            .await
            .unwrap()
            .into_inner(),
    )
    .unwrap();
    assert!(paused.paused);
    assert_eq!(paused.scope, Some(DispatchPauseScope::AllSpawns));
    assert_eq!(paused.origin.as_deref(), Some("operator"));

    let (_dir, settings, _) = service(Arc::new(ErrorDispatch));
    let error = settings
        .set_dispatch_paused(Request::new(proto::SetDispatchPausedRequest {
            paused: true,
            reason: Some("nope".into()),
            scope: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), "cannot pause");
}

#[tokio::test]
async fn concurrency_get_and_set_and_conditions_stuck_setting_product() {
    let (_dir, settings, catalog) = service(Arc::new(FixtureDispatch));
    let got = settings
        .set_dispatch_concurrency(Request::new(proto::SetDispatchConcurrencyRequest { limit: None }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(got.limit, 4);
    assert_eq!(got.max, 32);
    let set = settings
        .set_dispatch_concurrency(Request::new(proto::SetDispatchConcurrencyRequest { limit: Some(40) }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(set.limit, 32);
    assert_eq!(set.clamped_from, Some(40));

    let conditions = settings
        .get_conditions(Request::new(proto::GetConditionsRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert!(conditions.enabled && conditions.conditions.is_empty());

    let stuck = stuck_report_from_proto(
        settings
            .get_stuck_report(Request::new(proto::GetStuckReportRequest {
                minimum_age_secs: 3600,
                entered_since_epoch_s: Some(10),
            }))
            .await
            .unwrap()
            .into_inner()
            .report
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stuck.minimum_age_secs, 3600);
    assert_eq!(stuck.since_epoch_s, Some(10));

    let setting = setting_set_from_proto(
        settings
            .set_setting(Request::new(proto::SetSettingRequest {
                key: "client_api.listen".into(),
                enabled: None,
                value: Some("tailscale:9443".into()),
                int_value: None,
            }))
            .await
            .unwrap()
            .into_inner(),
    )
    .unwrap();
    assert_eq!(setting.key, "client_api.listen");
    assert_eq!(setting.value.as_deref(), Some("tailscale:9443"));

    let product = selected_product_from_proto(
        catalog
            .get_selected_product(Request::new(proto::GetSelectedProductRequest {}))
            .await
            .unwrap()
            .into_inner()
            .state
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(product, SelectedProductState::Selected { slug, .. } if slug == "boss"));

    let focus = dispatch_focus_state_from_proto(
        settings
            .update_dispatch_focus(Request::new(proto::UpdateDispatchFocusRequest {
                action: proto::DispatchFocusAction::Set as i32,
                targets: vec!["proj_1".into()],
            }))
            .await
            .unwrap()
            .into_inner(),
    )
    .unwrap();
    assert!(focus.active);
    assert_eq!(focus.targets[0].id, "proj_1");
}
