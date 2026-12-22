pub(crate) use boss_engine_app::app::test_api::*;
pub(crate) use boss_engine_app_test_support::prelude::*;
pub(crate) use boss_engine_runtime::config::RuntimeConfig;
pub(crate) use boss_protocol::TOPIC_ENGINE_HEALTH;

pub(crate) async fn route(ctx: Dispatch, request: FrontendRequest) {
    dispatch_request(ctx, request, false).await;
}
