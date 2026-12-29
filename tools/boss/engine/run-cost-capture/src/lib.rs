//! Transcript parsing and incremental per-run cost capture.
//!
//! Owns provider transcript parsing and incremental tail capture without
//! `WorkDb` or hub-custody dependencies; persistence, custody checks, and
//! path discovery stay in `boss_engine_runtime::run_cost_adapter`.

mod openrouter_requests;
mod run_cost;

pub use run_cost::{
    CaptureError, CapturePersistOutcome, ClaudeMainCall, ClaudeRecord, GROK_POST_HOOK_RECAPTURE_DELAY, MessageUsage,
    RunCostCaptureCore, RunCostPersistence, RunCostSnapshot, SYNTHETIC_MODEL, SubagentSource, TurnSettlement,
    active_time, claude_compact_boundary_uuid, claude_main_call, decode_claude_message_usage, decode_claude_record,
    decode_codex_message_usage, enumerate_subagent_transcripts, field, is_opencode_journal, merge_claude_chunk,
    nonnegative_i64, observed_claude_model,
};
