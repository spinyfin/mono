//! Independent policy RPC suite: numbered RPC modules, flags, trust and
//! authorization, automation payloads, approval prompts, and task notices.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled app fixture rlib
//! (`:app_test_support` via `app-test-support`) rather than compiling
//! production app sources.

mod helpers;
pub(crate) use helpers::*;

mod cases {
    mod approval_prompt;
    mod automation_payloads;
    mod blocking_dialog;
    mod description_checklist;
    mod driver_traffic_split;
    mod experiment_eligibility;
    mod feature_flags;
    mod guardrail_events;
    mod metadata_persistence;
    mod t02;
    mod t03;
    mod t04;
    mod t05;
    mod t06;
    mod t07;
    mod task_flag_audit;
    mod task_update_notice;
    mod trust_authorization;
}
