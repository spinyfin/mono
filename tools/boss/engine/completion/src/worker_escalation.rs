//! Worker escalation and blocker attention kinds.
//!
//! Effort escalation uses `boss propose effort-escalation --level <level> --reason "<why>"`.
//! Blockers use `boss propose blocked` or a terminal `boss propose done --outcome blocked`.
//! Both file attention items synchronously through the proposal apply pipeline.
//! Effort changes and run release are not automatic.
//!
//! Transcript markers (`[effort-escalation]`, `[blocked]`) and guidance-ask
//! prose are not scanned. Workers that cannot reach the proposal CLI leave
//! a live run undeclared; the nudge breaker surfaces that as a visible
//! failure rather than inferring a signal from the transcript.

pub use boss_engine_storage_values::attention_kinds::WORKER_BLOCKED_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND;
