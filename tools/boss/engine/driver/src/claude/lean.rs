//! Launch-line constants for Claude's lean-environment experiment.

/// Built-in tools removed from every Claude worker launch.
pub const CLAUDE_BASE_DISALLOWED_TOOLS: &[&str] = &["AskUserQuestion"];

/// Additional built-in tools removed when [`crate::LaunchOptions::lean_environment`]
/// is enabled (token-consumption investigation R3 step 1).
pub const CLAUDE_LEAN_EXTRA_DISALLOWED_TOOLS: &[&str] = &[
    "Artifact",
    "Workflow",
    "ScheduleWakeup",
    "SendFeedback",
    "ReportFindings",
];

/// Setting sources loaded under [`crate::LaunchOptions::lean_environment`].
/// Excludes the `user` source (the user-level `~/.claude/CLAUDE.md` and
/// `~/.claude/settings.json`) while keeping repository `CLAUDE.md`,
/// `.claude/CLAUDE.md` worker rules, and the `--settings` file carrying
/// Boss's hooks, permissions, and lean permission-dialog acknowledgements.
/// Verified against Claude Code 2.1.332.
pub const CLAUDE_LEAN_SETTING_SOURCES: &str = "project,local";

/// Top-level Claude Code `--settings` keys that skip the one-time bypass
/// and auto-mode acknowledgement dialogs.
///
/// Claude persists `skipDangerousModePermissionPrompt` and
/// `skipAutoPermissionPrompt` in the user-level `~/.claude/settings.json`.
/// `--setting-sources project,local` drops that file, so a treated launch
/// supplies these keys in the Boss `--settings` file; without them an
/// interactive launch stops on "Yes, I accept" (bypass mode) or shows the
/// auto-mode notice (auto mode). The live conformance test
/// `installed_claude_lean_interactive_tui_skips_permission_dialog_when_present`
/// confirms on 2.1.332 that the flag-supplied `--settings` file suppresses the
/// bypass dialog for `--dangerously-skip-permissions` launches and the auto-mode
/// notice for `--permission-mode auto` launches, each from a fresh `HOME`.
pub const CLAUDE_LEAN_PERMISSION_ACKNOWLEDGEMENTS: &[(&str, bool)] = &[
    ("skipDangerousModePermissionPrompt", true),
    ("skipAutoPermissionPrompt", true),
];
