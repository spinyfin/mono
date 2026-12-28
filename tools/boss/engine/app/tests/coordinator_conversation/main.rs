//! Independent coordinator conversation suite: chat, history, guidance, reset,
//! background handoff, CI verbs, and confinement.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled app fixture rlib
//! (`:app_test_support` via `app-test-support`) rather than compiling
//! production app sources.

mod helpers;
pub(crate) use helpers::*;

/// Re-export the compiled test API as `crate::app`, the path suite modules
/// use to reach it.
pub mod app {
    pub use boss_engine_app::app::test_api::*;
}

mod background_confinement;
mod bg_ci_verbs;
mod bg_coordinator_handoff_sync;
mod coordinator_chat;
mod coordinator_chat_stream;
mod coordinator_guidance;
mod coordinator_handoff;
mod coordinator_history;
mod coordinator_reset;
mod history_import_startup;
mod history_retention;
