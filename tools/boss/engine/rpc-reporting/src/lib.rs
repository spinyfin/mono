//! Reporting RPC owner. Runtime observations are supplied by the app adapter.

use boss_protocol::rpc::replies;
use boss_rpc_handler_context::RpcResult;
use std::sync::Arc;

use boss_protocol::rpc;
#[cfg(test)]
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_rpc_handler_context::{RequestContext, WorkItemResolver};
use boss_work_db::{WorkDb, WorkItem};

pub type Dispatch = RequestContext<dyn ReportingServices>;

pub trait ReportingServices: WorkItemResolver {
    fn feature_flags(&self) -> &boss_feature_flags::FeatureFlagsStore;
    fn usage_page_cache(&self) -> &boss_usage_report::UsagePageCache;
    fn spawn_coordinator_usage_refresh(self: Arc<Self>);
    fn probe_recorded_pid(&self, pid: Option<i64>) -> bool;
    fn quota_calibration(&self) -> Option<boss_protocol::QuotaCalibrationReport>;
    fn kiro_allowance(&self) -> boss_protocol::KiroAllowance;
}

pub mod activity;
pub mod attention_report;
pub mod cost;
pub mod flags;
pub mod history;
pub mod route;

pub use flags::{ACTIVITY_ACTOR_PICTURES, FLAG_DECLARATION};

#[cfg(test)]
mod tests;
#[cfg(test)]
use tests::TestServices;
