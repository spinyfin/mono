//! The part of the Codex rules preamble that says how to wait on a long
//! command. Command waiting is owned by the installed runtime; the rules keep
//! only the gate-result and no-`timeout` obligations.

/// Native long-command waiting rules. The runtime waits in its own way, and
/// the engine nudges an idle worker to declare a wait.
pub(crate) const WAITING_RULES: &str = "Do not claim a gate result without the real `exit_code`. Do not wrap\n\
`bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell\n\
`timeout`. A build that is still compiling is making progress.";

/// The closing sentence for the preamble's long-command paragraph.
pub(crate) const SLOW_COMMAND_RULE: &str = "Let slow\n\
commands run to their real `exit_code`.";
