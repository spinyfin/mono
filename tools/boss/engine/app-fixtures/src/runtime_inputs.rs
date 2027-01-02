//! Runtime inputs that external app suites feed into the server under test.
//!
//! Suites reach the runtime's and the live-state registry's test-only
//! entry points through here, so only this crate names the linked variants.

use boss_engine_live_worker_state::LiveWorkerStateRegistry;
pub use boss_engine_runtime::events_socket::IncomingHookEvent;
use boss_protocol::WorkerEvent;

/// A hook event as the engine's default hook-callback driver resolves it,
/// with no peer pid.
pub fn hook_event(event: WorkerEvent, run_id: Option<String>, transcript_path: Option<String>) -> IncomingHookEvent {
    boss_engine_runtime::hook_event(event, run_id, transcript_path)
}

/// Backdate (or postdate) the spawn time of the worker in `slot_id`.
pub fn set_worker_spawn_time(states: &LiveWorkerStateRegistry, slot_id: u8, epoch_secs: i64) {
    states.__fixture_control().set_spawn_time(slot_id, epoch_secs);
}
