//! Amazon Bedrock runtime settings: the startup mirror of its kill switches
//! and the human-only request that sets its routing mode.

use super::*;

/// Mirror Bedrock's kill switches into the work database at startup.
pub(super) fn mirror_startup_flags(
    work_db: &WorkDb,
    flags: &boss_feature_flags::FeatureFlagsStore,
) -> anyhow::Result<()> {
    work_db.set_bedrock_concurrency_cap(flags.is_enabled(boss_feature_flags::BEDROCK_CONCURRENCY_CAP_FLAG))?;
    work_db
        .set_bedrock_monthly_budget_enforcement(flags.is_enabled(boss_feature_flags::BEDROCK_MONTHLY_BUDGET_FLAG))?;
    work_db
        .set_bedrock_overflow_enforcement(flags.is_enabled(boss_feature_flags::BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG))?;
    work_db
        .set_bedrock_adaptive_concurrency(flags.is_enabled(boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG))?;
    Ok(())
}

pub(super) async fn handle_set_mode(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::SetBedrockRoutingMode { mode } = req else {
        unreachable!()
    };
    let before = work_db.bedrock_routing_setting().ok().map(|s| s.mode.as_str());
    match work_db.set_bedrock_routing_mode(mode) {
        Ok(setting) => {
            let caller_class = server_state.flag_change_caller_class(peer_pid, engine_meta::DEFAULT_FLAG_CHANGE_SOURCE);
            boss_engine_runtime::audit::record_event(
                "bedrock_routing_mode_changed",
                &serde_json::json!({
                    "action": "set",
                    "caller_class": caller_class,
                    "old_value": before,
                    "new_value": setting.mode.as_str(),
                    "request_id": request_id,
                }),
            );
            server_state.execution_coordinator.kick();
            let event = server_state.publish_and_traffic_split_event().await;
            send_response(&sink, &request_id, event);
        }
        Err(err) => {
            tracing::warn!(mode = mode.as_str(), %err, "bedrock_routing_mode: rejected");
            send_work_error(&sink, &request_id, err);
        }
    }
}
