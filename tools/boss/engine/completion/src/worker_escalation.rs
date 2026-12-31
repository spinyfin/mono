//! Worker escalation and blocker attention kinds.
//!
//! Effort escalation uses `boss propose effort-escalation --level <level> --reason "<why>"`.
//! Blockers use `boss propose blocked` or a terminal `boss propose done --outcome blocked`.
//! Blockers file an attention item synchronously through the proposal apply
//! pipeline. Effort escalations are applied there too: with
//! `auto_apply_effort_escalation` on (the default), task/chore effort changes
//! up to `large` and the run is released. A request for `max` is recorded
//! without changing effort or releasing the run
//! (`worker_effort_escalation_caps_at_large`, default on). With auto-apply
//! off, or without a task/chore effort field, an attention item is filed
//! instead and the run continues.
//!
//! Transcript markers (`[effort-escalation]`, `[blocked]`) and guidance-ask
//! prose are never turned into records. The one exception to not reading them:
//! a final message that still carries `[effort-escalation]`, with no effort
//! proposal filed, gets a corrective reply naming the command.
//!
//! Workers that cannot reach the proposal CLI leave a live run undeclared; the
//! nudge breaker surfaces that as a visible failure rather than inferring a
//! signal from the transcript.

pub use boss_engine_storage_values::attention_kinds::WORKER_BLOCKED_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND;
