//! Independent review/service RPC suite: review guide and drivers, PR
//! status, credentials, attachments, engine health, and spoke projections.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled app fixture rlib
//! (`:app_test_support` via `app-test-support`) rather than compiling
//! production app sources.

mod helpers;
pub(crate) use helpers::*;

mod cases {
    mod attachments;
    mod context;
    mod credentials;
    mod engine_health_report;
    mod engine_pool_config;
    mod frontend_metrics;
    mod pr_status;
    mod review_drivers;
    mod review_guide;
    mod review_guide_viewer;
    mod spoke_projection;
}
