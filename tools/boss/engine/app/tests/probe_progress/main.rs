//! Independent probe progress suite over the shared app fixture.

use boss_engine_app_fixtures::refuse_mid_turn_input_on_grok;
use boss_engine_app_fixtures::worker_prelude::*;
use boss_engine_app_fixtures::worker_routes as app;

mod awaiting_input_status;
mod driver_delivery_contract;
mod driver_start_signal;
mod grok_weekly_limit;
mod open_tool_calls;
mod probe_delivery;
mod probe_delivery_deadline;
mod probe_interrupt;
mod probe_nudge_displacement;
mod resumed_turn_activity;
mod semantic_progress_ingress;
mod worker_probe_dispatch;
