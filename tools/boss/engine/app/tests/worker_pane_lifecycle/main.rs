//! Independent worker pane lifecycle suite over the shared app fixture.

use boss_engine_app_fixtures::refuse_mid_turn_input_on_grok;
use boss_engine_app_fixtures::worker_prelude::*;
use boss_engine_app_fixtures::worker_routes as app;
use boss_engine_app_test_support::probe_helpers as probe_interrupt;

mod answer_agent_lifecycle;
mod open_document;
mod reveal_deadline;
mod shutdown_workers;
mod tmux_teardown;
mod tmux_worker_statuses;
mod transient_recovery_slot_release;
mod unpark_reconcile;
mod viewer_reconcile;
mod worker_pane_interaction;
mod worker_pane_lifecycle;
mod worker_pane_reattach;
mod worker_process_reaping;
mod worker_readoption;
mod worker_readoption_confinement;
mod worker_stop;
mod worker_tier;
