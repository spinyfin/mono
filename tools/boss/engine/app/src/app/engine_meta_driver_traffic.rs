//! Driver traffic-split frontend handlers, split out of `engine_meta.rs`.

use super::super::*;
use super::DEFAULT_FLAG_CHANGE_SOURCE;
use boss_protocol::DriverTrafficSplit;

pub(crate) async fn handle_get_driver_traffic_split(ctx: Dispatch, req: rpc::GetDriverTrafficSplit) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetDriverTrafficSplit = req;
    if let Err(err) = work_db.get_driver_traffic_split() {
        send_work_error(&sink, &request_id, err);
        return;
    }
    send_response(&sink, &request_id, server_state.traffic_split_event());
}

pub(crate) async fn handle_set_driver_traffic_split(ctx: Dispatch, req: rpc::SetDriverTrafficSplit) {
    let rpc::SetDriverTrafficSplit { split } = req;
    let before = ctx.work_db.get_driver_traffic_split().ok();
    let caller_class = ctx
        .server_state
        .flag_change_caller_class(ctx.peer_pid, DEFAULT_FLAG_CHANGE_SOURCE);
    let reset_streaks = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG);
    let result = ctx
        .work_db
        .set_driver_traffic_split_with_streak_reset(split, reset_streaks);
    reply_driver_traffic_split(ctx, split, result, before, caller_class).await;
}

fn driver_traffic_levels_flag_off_error(ctx: &Dispatch) -> bool {
    if ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::DRIVER_TRAFFIC_LEVELS_FLAG)
    {
        return false;
    }
    send_work_error(
        &ctx.sink,
        &ctx.request_id,
        "driver_traffic_levels is off; set exact percentages instead",
    );
    true
}

pub(crate) async fn handle_set_driver_traffic_level(ctx: Dispatch, req: rpc::SetDriverTrafficLevel) {
    let rpc::SetDriverTrafficLevel { driver, level } = req;
    if driver_traffic_levels_flag_off_error(&ctx) {
        return;
    }
    let before = ctx.work_db.get_driver_traffic_split().ok();
    let caller_class = ctx
        .server_state
        .flag_change_caller_class(ctx.peer_pid, DEFAULT_FLAG_CHANGE_SOURCE);
    let reset_streaks = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG);
    let result = ctx
        .work_db
        .set_driver_traffic_level_with_streak_reset(&driver, level, reset_streaks);
    let proposed = result.as_ref().copied().unwrap_or_else(|_| before.unwrap_or_default());
    reply_driver_traffic_split(ctx, proposed, result, before, caller_class).await;
}

pub(crate) async fn handle_preview_driver_traffic_level(ctx: Dispatch, req: rpc::PreviewDriverTrafficLevel) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::PreviewDriverTrafficLevel { driver, level } = req;
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::DRIVER_TRAFFIC_LEVELS_FLAG)
    {
        send_work_error(
            &sink,
            &request_id,
            "driver_traffic_levels is off; set exact percentages instead",
        );
        return;
    }
    match work_db.preview_driver_traffic_level(&driver, level) {
        Ok((split, levels)) => {
            let mut event = server_state.traffic_split_event();
            if let FrontendEvent::DriverTrafficSplitResult {
                split: configured,
                levels: status,
                ..
            } = &mut event
            {
                *configured = split;
                *status = levels;
            }
            send_response(&sink, &request_id, event);
        }
        Err(err) => send_work_error(&sink, &request_id, err),
    }
}

fn log_driver_traffic_split(split: DriverTrafficSplit, err: Option<&dyn std::fmt::Display>) {
    if let Some(err) = err {
        tracing::warn!(
            grok = split.grok,
            claude = split.claude,
            codex = split.codex,
            agy = split.agy,
            agy_3p = split.agy_3p,
            zero_share_exclusions = ?split.zero_share_exclusions(),
            %err,
            "driver_traffic_split: rejected",
        );
    } else {
        tracing::info!(
            grok = split.grok,
            claude = split.claude,
            codex = split.codex,
            agy = split.agy,
            agy_3p = split.agy_3p,
            zero_share_exclusions = ?split.zero_share_exclusions(),
            "driver_traffic_split: updated",
        );
    }
}

async fn reply_driver_traffic_split(
    ctx: Dispatch,
    proposed: DriverTrafficSplit,
    result: anyhow::Result<DriverTrafficSplit>,
    before: Option<DriverTrafficSplit>,
    caller_class: &'static str,
) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    match result {
        Ok(applied) => {
            log_driver_traffic_split(applied, None);
            boss_engine_runtime::audit::record_event(
                "driver_traffic_split_changed",
                &serde_json::json!({
                    "action": "set",
                    "caller_class": caller_class,
                    "setting": "driver_traffic_split",
                    "old_value": before,
                    "new_value": applied,
                    "request_id": request_id,
                }),
            );
            // Unset routing switches are derived from the split, so refresh
            // the router-flags snapshot after every split edit.
            if let Err(err) = super::engine_meta::push_router_flags(&server_state.work_db, &server_state.feature_flags)
            {
                send_work_error(&sink, &request_id, err);
                return;
            }
            let streak_withdrawn = server_state.withdraw_disabled_traffic_pre_start_streaks();
            let event = server_state
                .publish_and_traffic_split_event_with_health(streak_withdrawn)
                .await;
            send_response(&sink, &request_id, event);
        }
        Err(err) => {
            log_driver_traffic_split(proposed, Some(&err));
            send_work_error(&sink, &request_id, err);
        }
    }
}
