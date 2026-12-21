//! JSONL fixtures owned by this crate and reused by persistence and coordinator tests.

pub const AGY_PLANNER: &str = include_str!("../src/run_cost/testdata/agy_planner.jsonl");
pub const CLAUDE_2_1_336_ABORTED: &str = include_str!("../src/run_cost/testdata/claude_2_1_336_aborted.jsonl");
pub const CLAUDE_2_1_336_TIMING: &str = include_str!("../src/run_cost/testdata/claude_2_1_336_timing.jsonl");
pub const CLAUDE_2_1_336_TUI: &str = include_str!("../src/run_cost/testdata/claude_2_1_336_tui.jsonl");
pub const CLAUDE_COMPACTED: &str = include_str!("../src/run_cost/testdata/claude_compacted.jsonl");
pub const CLAUDE_SYNTHETIC_FAILED: &str = include_str!("../src/run_cost/testdata/claude_synthetic_failed.jsonl");
pub const CODEX_0_169_ABORTED: &str = include_str!("../src/run_cost/testdata/codex_0_169_aborted.jsonl");
pub const CODEX_0_169_COMPLETE: &str = include_str!("../src/run_cost/testdata/codex_0_169_complete.jsonl");
pub const CODEX_SYNTHETIC_FAILED: &str = include_str!("../src/run_cost/testdata/codex_synthetic_failed.jsonl");
pub const COORDINATOR_SESSION: &str = include_str!("../src/run_cost/testdata/coordinator_session.jsonl");
pub const GROK_TURNS: &str = include_str!("../src/run_cost/testdata/grok_turns.jsonl");
pub const KIRO: &str = include_str!("../src/run_cost/testdata/kiro.jsonl");
pub const KIRO_NATIVE: &str = include_str!("../src/run_cost/testdata/kiro_native.jsonl");
