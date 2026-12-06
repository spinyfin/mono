/// Window Claude workers pass as `--autocompact`. Unconditional: every Claude
/// launch uses this value. Compact instructions in the worker rules match it.
pub const CLAUDE_WORKER_AUTO_COMPACT_WINDOW: &str = "200k";

/// Background-terminal timeout, in milliseconds, treated Codex workers
/// launch with (see [`LaunchOptions::codex_background_terminal_timeout_ms`]).
/// Fifteen minutes: three times Codex's 300000 default, and still well
/// inside the engine's 30-minute stale-worker threshold, so a worker
/// blocked in one long poll is not mistaken for a stuck one.
pub const CODEX_BLOCKING_WAITS_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 900_000;

/// Worker rule telling a worker not to narrate between tool calls while keeping
/// deliverables and required structured outputs intact. Names nothing about why
/// it is there: a worker has no use for the experiment it happens to be in.
/// Delivered through [`LaunchOptions::worker_output_directive`] on drivers with
/// an instruction channel, or at the top of the prompt for drivers without one.
pub const TERSE_WORKER_OUTPUT_DIRECTIVE: &str = "**Do not narrate between tool calls.** No one is watching your terminal. Do not announce next steps, restate plans, or recap what you just did between tool calls — invoke tools directly. Write full prose only where it is consumed: commit messages, PR titles and bodies, code comments, design or investigation documents and other files you are asked to write, and direct replies to questions or probes. Keep any required structured markers or final-output sections intact; otherwise, end with at most a few lines stating the outcome and anything that needs a human.";

/// Plain launch knobs the runner builds from a launch's experiment arms
/// and hands to the driver. Drivers never see an experiment key: they
/// apply these options, and the default (every field unset) is today's
/// launch line aside from Claude's permanent `--autocompact` window.
/// Later launch experiments append fields here, with [`Default`] leaving
/// existing call sites on the control path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, bon::Builder)]
pub struct LaunchOptions {
    /// Launch Claude without the personal environment: disable skills and slash commands, ignore inherited MCP
    /// servers, exclude the user-level `CLAUDE.md` and `~/.claude/settings.json` via `--setting-sources project,local`
    /// (user `permissions` / `autoMode` settings are dropped; the worker `--settings` file supplies the bypass/auto
    /// acknowledgement keys so treated interactive launches do not stop on "Yes, I accept"), and remove unused
    /// built-in tools by name. `false` keeps today's launch line.
    #[builder(default)]
    pub lean_environment: bool,
    /// Codex `background_terminal_max_timeout` in milliseconds: the longest
    /// an empty `write_stdin` poll may wait for a running command. `None`
    /// keeps Codex's own default (300000). The same value is written into
    /// the rules preamble as the poll yield, so the agent is asked for a
    /// yield the setting actually allows.
    pub codex_background_terminal_timeout_ms: Option<u64>,
    /// Text the driver delivers through its own developer/system instruction
    /// channel, appended to whatever instructions the driver already carries:
    /// Claude `--append-system-prompt`, Codex `-c developer_instructions=`,
    /// Grok `--rules`. `None` keeps today's launch line. A driver with no
    /// such channel (Agy) ignores it, so the runner must not set it for one
    /// (see `worker_launch_options` in `runner/pane_spawn.rs` and
    /// `driver_has_worker_instruction_channel` in `runner/prompt/tool_use.rs`).
    pub worker_output_directive: Option<&'static str>,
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
    /// The engine arms the CI-watch gate (see [`crate::experiment_guards`]).
    #[builder(default)]
    pub ci_watch_guard: bool,
}
