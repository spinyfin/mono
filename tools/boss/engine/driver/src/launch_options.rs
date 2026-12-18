/// Window Claude workers pass as `--autocompact`. Unconditional: every Claude
/// launch uses this value. Compact instructions in the worker rules match it.
pub const CLAUDE_WORKER_AUTO_COMPACT_WINDOW: &str = "200k";

/// Background-terminal timeout, in milliseconds, treated Codex workers
/// launch with (see [`LaunchOptions::codex_background_terminal_timeout_ms`]).
/// Fifteen minutes: three times Codex's 300000 default, and still well
/// inside the engine's 30-minute stale-worker threshold, so a worker
/// blocked in one long poll is not mistaken for a stuck one.
pub const CODEX_BLOCKING_WAITS_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 900_000;

/// Plain launch knobs the runner builds from a launch's experiment arms
/// and hands to the driver. Drivers never see an experiment key: they
/// apply these options. Defaults include Claude's unattended-launch protection
/// and permanent `--autocompact` window.
/// Later launch experiments append fields here, with [`Default`] leaving
/// existing call sites on the control path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, bon::Builder)]
pub struct LaunchOptions {
    /// Emergency opt-out of Claude worker panel, prompt, and updater suppression.
    /// False keeps unattended launches protected, including callers without a flag store.
    #[builder(default)]
    pub disable_claude_noninteractive: bool,
    /// Runtime native admission switches used when spawning or resuming a worker.
    pub boundary_control: Option<crate::BoundaryControlOptions>,
    /// Launch Claude without the personal environment: disable skills and slash commands, ignore inherited MCP
    /// servers, exclude the user-level `CLAUDE.md` and `~/.claude/settings.json` via `--setting-sources project,local`
    /// (user `permissions` / `autoMode` settings are dropped; the worker `--settings` file supplies the bypass/auto
    /// acknowledgement keys so treated interactive launches do not stop on "Yes, I accept"), and remove unused
    /// built-in tools by name. `false` keeps today's launch line.
    #[builder(default)]
    pub lean_environment: bool,
    /// Codex `background_terminal_max_timeout` in milliseconds: the longest
    /// an empty `write_stdin` poll may wait for a running command. `None`
    /// keeps Codex's own default (300000). Legacy polling guidance uses the
    /// same value; native guidance leaves the tool arguments to Codex.
    pub codex_background_terminal_timeout_ms: Option<u64>,
    /// Skip the local pre-push checkleft gate (`ci_as_checkleft` experiment):
    /// omit the PreToolUse checkleft push guard, update the generated agent
    /// rules preamble so it does not require pre-push `checkleft run`, and
    /// export [`CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV`] on the worker so cube's
    /// push path skips the gate for this run only. `false` (the default) keeps
    /// every pre-push checkleft gate enforced.
    #[builder(default)]
    pub skip_prepush_checkleft_gate: bool,
    /// Lower the per-read output cap (see [`crate::experiment_guards`]); the engine arms the ranged-read gate.
    #[builder(default)]
    pub ranged_reads: bool,
    /// Omit the CI polling guard when the `ci_polling_guard` kill-switch
    /// feature flag is explicitly off. `false` (the default) keeps the guard armed.
    #[builder(default)]
    pub disable_ci_polling_guard: bool,
    /// Keep the in-turn waiting instructions when the `end_turn_while_waiting`
    /// kill-switch feature flag is off. Applies only when native waiting is
    /// disabled; then false restores the declare-wait-and-end-turn policy.
    #[builder(default)]
    pub restore_in_turn_polling: bool,
    /// Restore legacy waiting guidance when `native_command_waiting` is off.
    /// False lets the installed runtime own command waiting and completion.
    #[builder(default)]
    pub disable_native_command_waiting: bool,
}
