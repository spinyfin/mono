//! Shared checkleft pre-push preamble sentences and PreToolUse guard constants.

/// Shared head of every driver's agent-rules preamble template. `{checkleft}`
/// is a placeholder each driver's `agent_rules_preamble` fills in from
/// [`checkleft_preamble_sentence`].
macro_rules! agent_rules_preamble {
    ($observation:literal, $extra:literal) => {
        concat!(
            "You are running inside a managed worker session. The engine\n\
     spawned you in a leased cube workspace and observes this session\n\
     ",
            $observation,
            "\n\
     {checkleft}\n\
     Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run`\n\
     in a shell `timeout`.",
            $extra
        )
    };
}

/// Environment variable set on treated `ci_as_checkleft` worker runs to tell
/// `cube`'s push path to skip its pre-push checkleft gate for that run only.
/// Kept in lockstep with `SKIP_CHECKLEFT_GATE_ENV` in
/// `tools/cube/src/app/checkleft_gate.rs`.
pub const CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV: &str = "CUBE_SKIP_PREPUSH_CHECKLEFT_GATE";

/// Exact token value exported under [`CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV`]
/// for treated `ci_as_checkleft` runs. Kept in lockstep with
/// `SKIP_CHECKLEFT_GATE_VALUE` in `tools/cube/src/app/checkleft_gate.rs`.
pub const CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE: &str = "ci_as_checkleft";

/// Source of the deterministic pre-push checkleft gate (PreToolUse hook).
pub const CHECKLEFT_PUSH_GUARD_SCRIPT: &str = include_str!("checkleft_push_guard.py");

/// The checkleft sentence shared by every driver's `agent_rules_preamble`
/// (see [`crate::AgentDriver::agent_rules_preamble`]). `bin/checkleft` only
/// exists in a workspace whose `REPOBIN.toml` declares checkleft; a repo that
/// doesn't must not be told to run a path that isn't there.
pub fn checkleft_preamble_sentence(checkleft_pinned: bool) -> &'static str {
    if checkleft_pinned {
        "For ordinary pre-push validation, run `bin/checkleft run` with no flags; use\n\
         `bin/checkleft --all` only in CI, when modifying checkleft itself, or with a\n\
         strong stated justification."
    } else {
        "For ordinary pre-push validation, run this repository's sanctioned checkleft\n\
         entry point with no flags (whatever `checkleft` resolves to on PATH here); use\n\
         its all-checks mode only in CI, when modifying checkleft itself, or with a\n\
         strong stated justification."
    }
}

/// [`checkleft_preamble_sentence`] with the `ci_as_checkleft` option applied.
/// When `skip_prepush_checkleft_gate` is `false`, returns the control sentence
/// byte-for-byte. When `true`, instructs the worker not to run a pre-push
/// `checkleft run` (CI enforces checkleft on every push; individual checks may
/// still be run locally while fixing a specific lint failure).
pub fn checkleft_preamble_sentence_for_options(
    checkleft_pinned: bool,
    skip_prepush_checkleft_gate: bool,
) -> &'static str {
    if !skip_prepush_checkleft_gate {
        return checkleft_preamble_sentence(checkleft_pinned);
    }
    if checkleft_pinned {
        "Do NOT run a pre-push `bin/checkleft run` before pushing: CI runs checkleft\n\
         on every push for this run. Wait for CI after pushing and fix any checkleft\n\
         failures in the same session; you may still run individual checks locally\n\
         while fixing a specific lint failure (use `bin/checkleft --all` only when\n\
         modifying checkleft itself or with a strong stated justification)."
    } else {
        "Do NOT run a pre-push `checkleft run` before pushing: CI runs checkleft on\n\
         every push for this run. Wait for CI after pushing and fix any checkleft\n\
         failures in the same session; you may still run individual checks locally\n\
         while fixing a specific lint failure (use its all-checks mode only when\n\
         modifying checkleft itself or with a strong stated justification)."
    }
}
