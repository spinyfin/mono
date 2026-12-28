//! Independent board and dispatch integration suite using the compiled app fixture.

mod helpers;
use helpers::*;

mod board_drag_gated_revision;
mod board_drag_launch;
mod board_drag_refusal;
mod dispatch_focus;
mod dispatch_pause;
mod human_step_completion;
mod pause_broadcast;
mod pause_bypass_held_ready;
mod project_archive_cascade;
mod selected_product;
mod transition_dispatch_gap;
mod work_tree_delta;
