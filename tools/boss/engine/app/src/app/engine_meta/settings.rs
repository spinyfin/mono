//! Settings and off-machine backup RPC handlers, split out of `engine_meta.rs`
//! to keep that file under the line-count limit.

use super::*;

pub(in crate::app) async fn handle_get_settings(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetSettings = req else {
        unreachable!()
    };
    {
        let snapshots = server_state.settings.snapshot_all();
        let throttle = match boss_engine_runtime::worker_throttle::snapshot(&server_state.work_db) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                send_work_error(&sink, &request_id, err.to_string());
                return;
            }
        };
        let settings = snapshots
            .into_iter()
            .map(|snap| boss_protocol::SettingSnapshot {
                key: snap.key,
                description: snap.description,
                default_enabled: snap.default_enabled,
                enabled: snap.enabled,
            })
            .chain(std::iter::once(throttle))
            .collect();
        let string_settings = server_state
            .settings
            .snapshot_string_settings()
            .into_iter()
            .map(|snap| boss_protocol::StringSettingSnapshot {
                key: snap.key,
                description: snap.description,
                default_value: snap.default_value,
                value: snap.value,
                allowed_values: snap.allowed_values,
                allows_custom: snap.allows_custom,
            })
            .collect();
        let int_settings = server_state
            .settings
            .snapshot_int_settings()
            .into_iter()
            .map(|snap| boss_protocol::IntSettingSnapshot {
                key: snap.key,
                description: snap.description,
                default_value: snap.default_value,
                value: snap.value,
                min: snap.min,
                max: snap.max,
            })
            .collect();
        let coordinators = Some(server_state.coordinators_config_snapshot());
        send_response(
            &sink,
            &request_id,
            FrontendEvent::SettingsList {
                settings,
                string_settings,
                int_settings,
                coordinators,
            },
        );
    }
}

fn offsite_wire(
    config: &boss_engine_offsite_backup::OffsiteConfig,
    load_error: Option<String>,
) -> boss_protocol::OffsiteBackupSettings {
    boss_protocol::OffsiteBackupSettings {
        enabled: config.enabled,
        destination: config
            .destination
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        keep_hourly: u32::try_from(config.keep_hourly).unwrap_or(u32::MAX),
        keep_daily: u32::try_from(config.keep_daily).unwrap_or(u32::MAX),
        load_error,
    }
}

pub(in crate::app) async fn handle_get_offsite_backup(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetOffsiteBackup = req else {
        unreachable!()
    };
    let settings = match server_state.settings.offsite_config() {
        Ok(config) => offsite_wire(&config, None),
        Err(err) => offsite_wire(
            &boss_engine_offsite_backup::OffsiteConfig::default(),
            Some(format!("{err:#}")),
        ),
    };
    send_response(&sink, &request_id, FrontendEvent::OffsiteBackupSettings { settings });
}

pub(in crate::app) async fn handle_set_offsite_backup(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetOffsiteBackup {
        enabled,
        destination,
        keep_hourly,
        keep_daily,
    } = req
    else {
        unreachable!()
    };
    let config = boss_engine_offsite_backup::OffsiteConfig {
        enabled,
        destination: destination
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty())
            .map(std::path::PathBuf::from),
        keep_hourly: keep_hourly as usize,
        keep_daily: keep_daily as usize,
    };
    match server_state.settings.set_offsite_config(&config) {
        Ok(()) => {
            tracing::info!(
                enabled,
                "settings: off-machine backup configured via macOS Settings window"
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::OffsiteBackupSettings {
                    settings: offsite_wire(&config, None),
                },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, format!("{err:#}")),
    }
}

pub(in crate::app) async fn handle_set_setting(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetSetting {
        key,
        enabled,
        value,
        int_value,
    } = req
    else {
        unreachable!()
    };
    let is_bool = key == boss_engine_runtime::worker_throttle::SETTING_KEY
        || boss_engine_runtime::settings::SettingsStore::is_bool_setting(&key);
    let is_string = boss_engine_runtime::settings::SettingsStore::is_string_setting(&key);
    let is_int = boss_engine_runtime::settings::SettingsStore::is_int_setting(&key);

    if is_bool {
        let Some(flag) = enabled else {
            send_work_error(
                &sink,
                &request_id,
                format!("boolean setting {key:?} requires `enabled`"),
            );
            return;
        };
        if value.is_some() || int_value.is_some() {
            send_work_error(
                &sink,
                &request_id,
                format!("boolean setting {key:?} only accepts `enabled`"),
            );
            return;
        }
        let result = if key == boss_engine_runtime::worker_throttle::SETTING_KEY {
            boss_engine_runtime::worker_throttle::set(&server_state.work_db, flag)
        } else {
            server_state.settings.set(&key, flag)
        };
        match result {
            Ok(()) => {
                tracing::info!(
                    %key,
                    enabled = flag,
                    "settings: toggled via macOS Settings window",
                );
                let coordinators = Some(server_state.coordinators_config_snapshot());
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::SettingSet {
                        key,
                        enabled: flag,
                        value: None,
                        int_value: None,
                        coordinators,
                    },
                );
            }
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }

    if is_string {
        let Some(new_value) = value else {
            send_work_error(&sink, &request_id, format!("string setting {key:?} requires `value`"));
            return;
        };
        if enabled.is_some() || int_value.is_some() {
            send_work_error(
                &sink,
                &request_id,
                format!("string setting {key:?} only accepts `value`"),
            );
            return;
        }
        match server_state.settings.set_string(&key, &new_value) {
            Ok(()) => {
                tracing::info!(
                    %key,
                    value = %new_value,
                    "settings: updated string setting",
                );
                if key == boss_engine_runtime::settings::BG_COORDINATOR_MODEL_SETTING
                    || key == boss_engine_runtime::settings::BG_COORDINATOR_EFFORT_SETTING
                {
                    server_state.wake_bg_coordinator();
                }
                let recover_failed_start = key == boss_engine_runtime::settings::COORDINATOR_DRIVER_SETTING
                    && should_recover_coordinator_after_driver_change(&server_state);
                server_state.broadcast_engine_pool_config().await;
                let coordinators = Some(server_state.coordinators_config_snapshot());
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::SettingSet {
                        key,
                        enabled: false,
                        value: Some(new_value),
                        int_value: None,
                        coordinators,
                    },
                );
                if recover_failed_start && server_state.app_session.lock().await.is_some() {
                    let state = server_state.clone();
                    boss_task_scope::spawn(async move {
                        sessions::attach_coordinator_to_registered_app(state).await;
                    });
                }
            }
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }

    if is_int {
        let Some(new_value) = int_value else {
            send_work_error(
                &sink,
                &request_id,
                format!("integer setting {key:?} requires `int_value`"),
            );
            return;
        };
        if enabled.is_some() || value.is_some() {
            send_work_error(
                &sink,
                &request_id,
                format!("integer setting {key:?} only accepts `int_value`"),
            );
            return;
        }
        match server_state.settings.set_int(&key, new_value) {
            Ok(()) => {
                tracing::info!(
                    %key,
                    int_value = new_value,
                    "settings: updated integer setting",
                );
                let coordinators = Some(server_state.coordinators_config_snapshot());
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::SettingSet {
                        key,
                        enabled: false,
                        value: None,
                        int_value: Some(new_value),
                        coordinators,
                    },
                );
            }
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }

    send_work_error(&sink, &request_id, format!("unknown setting: {key}"));
}
