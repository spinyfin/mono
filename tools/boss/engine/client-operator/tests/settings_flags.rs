//! SettingsService flag and driver-traffic handlers over a dispatching runtime.

use std::sync::{Arc, Mutex};

use boss_client_operator::settings_hosts::SettingsServiceImpl;
use boss_client_operator_test_support::{RuntimeExtension, TestRuntime};
use boss_feature_flags::{CLIENT_OPERATOR_API_FLAG, FeatureFlagsStore};
use boss_protocol::{
    BedrockMaxWorkersSetting, DriverEffectiveRouting, DriverTrafficLevelsStatus, DriverTrafficSplit,
    FeatureFlagSnapshot, FrontendEvent, FrontendRequest,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::settings_service_server::SettingsService;
use boss_work_db::WorkDb;
use tonic::{Code, Request, Status};

struct FlagsTrafficExt {
    flags: Arc<FeatureFlagsStore>,
    split: Mutex<DriverTrafficSplit>,
    max_workers: Mutex<u32>,
}

fn wire_flag(snap: boss_feature_flags::FeatureFlagSnapshot) -> FeatureFlagSnapshot {
    FeatureFlagSnapshot {
        name: snap.name,
        description: snap.description,
        category: snap.category,
        default_enabled: snap.default_enabled,
        enabled: snap.enabled,
        capability_present: snap.capability_present,
        overridden: snap.overridden,
        state_since_epoch_s: snap.state_since_epoch_s,
        state_since_exact: snap.state_since_exact,
    }
}

fn traffic_result(split: DriverTrafficSplit, max_workers: u32) -> FrontendEvent {
    FrontendEvent::DriverTrafficSplitResult {
        split,
        routing: DriverEffectiveRouting {
            bedrock_max_workers: Some(BedrockMaxWorkersSetting {
                max_workers,
                upper_bound: 8,
                cap_enabled: true,
            }),
            ..DriverEffectiveRouting::default()
        },
        levels: DriverTrafficLevelsStatus::default(),
    }
}

#[async_trait::async_trait]
impl RuntimeExtension for FlagsTrafficExt {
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
            FrontendRequest::ListFeatureFlags => FrontendEvent::FeatureFlagsList {
                flags: self.flags.snapshot_all(None).into_iter().map(wire_flag).collect(),
                experiments: self
                    .flags
                    .list_experiments()
                    .into_iter()
                    .map(boss_feature_flags::experiment_list_entry)
                    .collect(),
            },
            FrontendRequest::SetFeatureFlag { name, enabled, source } => {
                assert_eq!(source.as_deref(), Some("bossctl"));
                match self.flags.set(&name, enabled) {
                    Ok(()) => FrontendEvent::FeatureFlagSet { name, enabled },
                    Err(error) => FrontendEvent::WorkError {
                        message: error.to_string(),
                    },
                }
            }
            FrontendRequest::UnsetFeatureFlag { name, source } => {
                assert_eq!(source.as_deref(), Some("bossctl"));
                match self.flags.unset(&name) {
                    Ok(_) => FrontendEvent::FeatureFlagSet {
                        enabled: self.flags.is_enabled(&name),
                        name,
                    },
                    Err(error) => FrontendEvent::WorkError {
                        message: error.to_string(),
                    },
                }
            }
            FrontendRequest::GetDriverTrafficSplit => {
                traffic_result(*self.split.lock().unwrap(), *self.max_workers.lock().unwrap())
            }
            FrontendRequest::SetDriverTrafficLevel { .. } => {
                traffic_result(*self.split.lock().unwrap(), *self.max_workers.lock().unwrap())
            }
            FrontendRequest::SetDriverTrafficSplit { split } => {
                *self.split.lock().unwrap() = split;
                traffic_result(split, *self.max_workers.lock().unwrap())
            }
            FrontendRequest::SetDriverPacingOverride { .. } => {
                traffic_result(*self.split.lock().unwrap(), *self.max_workers.lock().unwrap())
            }
            FrontendRequest::SetBedrockMaxWorkers { max_workers } => {
                *self.max_workers.lock().unwrap() = max_workers;
                traffic_result(*self.split.lock().unwrap(), max_workers)
            }
            other => FrontendEvent::Error {
                message: format!("unexpected {other:?}"),
            },
        })
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    flags: Arc<FeatureFlagsStore>,
    service: SettingsServiceImpl,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    let extension = Arc::new(FlagsTrafficExt {
        flags: flags.clone(),
        split: Mutex::new(DriverTrafficSplit {
            claude: 100,
            ..DriverTrafficSplit::default()
        }),
        max_workers: Mutex::new(2),
    });
    let service = SettingsServiceImpl::new(Arc::new(
        TestRuntime::new(db)
            .with_feature_flags(flags.clone())
            .with_extension(extension),
    ));
    Setup {
        _dir: dir,
        flags,
        service,
    }
}

#[tokio::test]
async fn list_set_and_unset_feature_flags_round_trip_the_store() {
    let setup = setup();
    let listed = setup
        .service
        .list_feature_flags(Request::new(proto::ListFeatureFlagsRequest {}))
        .await
        .unwrap()
        .into_inner();
    let flag = listed
        .flags
        .iter()
        .find(|flag| flag.name == CLIENT_OPERATOR_API_FLAG)
        .expect("client_operator_api is registered");
    assert!(flag.enabled);
    assert!(flag.default_enabled);

    let set = setup
        .service
        .set_feature_flag(Request::new(proto::SetFeatureFlagRequest {
            name: CLIENT_OPERATOR_API_FLAG.to_owned(),
            enabled: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(set.name, CLIENT_OPERATOR_API_FLAG);
    assert!(!set.enabled);
    assert!(!setup.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));

    let unset = setup
        .service
        .unset_feature_flag(Request::new(proto::UnsetFeatureFlagRequest {
            name: CLIENT_OPERATOR_API_FLAG.to_owned(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(unset.enabled);
    assert!(setup.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));
}

#[tokio::test]
async fn unknown_flag_change_is_a_failed_precondition() {
    let setup = setup();
    let error = setup
        .service
        .set_feature_flag(Request::new(proto::SetFeatureFlagRequest {
            name: "no_such_flag".into(),
            enabled: true,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().starts_with("feature flag change failed:"),
        "{}",
        error.message()
    );
}

#[tokio::test]
async fn driver_traffic_get_set_split_level_pacing_and_bedrock_round_trip() {
    let setup = setup();
    let got = setup
        .service
        .get_driver_traffic(Request::new(proto::GetDriverTrafficRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(got.split.as_ref().unwrap().claude, 100);

    let split = proto::DriverTrafficSplit {
        grok: 10,
        claude: 60,
        codex: 30,
        ..Default::default()
    };
    let set = setup
        .service
        .set_driver_traffic_split(Request::new(proto::SetDriverTrafficSplitRequest { split: Some(split) }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(set.split.unwrap().grok, 10);

    let level = setup
        .service
        .set_driver_traffic_level(Request::new(proto::SetDriverTrafficLevelRequest {
            driver: "grok".into(),
            level: proto::DriverTrafficLevel::ALot as i32,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(level.split.unwrap().claude, 60);

    setup
        .service
        .set_driver_pacing_override(Request::new(proto::SetDriverPacingOverrideRequest {
            driver: "claude".into(),
            override_mode: Some(proto::DriverPacingOverride {
                mode: proto::DriverPacingOverrideMode::Auto as i32,
                cap_max_workers: None,
            }),
        }))
        .await
        .unwrap();

    let bedrock = setup
        .service
        .set_bedrock_max_workers(Request::new(proto::SetBedrockMaxWorkersRequest { max_workers: 4 }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(bedrock.routing.unwrap().bedrock_max_workers.unwrap().max_workers, 4);
}

#[tokio::test]
async fn missing_traffic_split_is_invalid_argument() {
    let setup = setup();
    let error = setup
        .service
        .set_driver_traffic_split(Request::new(proto::SetDriverTrafficSplitRequest { split: None }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("split"), "{}", error.message());
}
