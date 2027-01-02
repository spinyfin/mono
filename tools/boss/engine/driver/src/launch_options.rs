use boss_protocol::ExecutionKind;

/// Window Claude workers pass as `--autocompact`, except project-design
/// workers which omit `--autocompact` and use Claude Code's default. Compact
/// instructions in the worker rules still apply.
pub const CLAUDE_WORKER_AUTO_COMPACT_WINDOW: &str = "200k";

/// Whether a Claude worker launch passes `--autocompact 200k` or omits the
/// argument so Claude Code applies its own default auto-compact threshold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoCompactWindow {
    /// Pass `--autocompact 200k`. Default for all Claude workers other than
    /// `project_design`.
    #[default]
    Limit200k,
    /// Omit `--autocompact` so Claude Code uses its own default threshold.
    ClaudeDefault,
}

impl AutoCompactWindow {
    /// The `--autocompact` argument value to pass, or `None` when the
    /// argument should be omitted.
    pub const fn as_arg(self) -> Option<&'static str> {
        match self {
            Self::Limit200k => Some(CLAUDE_WORKER_AUTO_COMPACT_WINDOW),
            Self::ClaudeDefault => None,
        }
    }
}

/// Choose the Claude `--autocompact` behavior for an execution kind.
pub fn claude_auto_compact_window_for(kind: &ExecutionKind) -> AutoCompactWindow {
    match kind {
        ExecutionKind::ProjectDesign => AutoCompactWindow::ClaudeDefault,
        _ => AutoCompactWindow::Limit200k,
    }
}

/// Plain launch knobs the runner builds from a launch's experiment arms
/// and execution kind, and hands to the driver. Drivers never see an
/// experiment key: they apply these options. Defaults include Claude's
/// unattended-launch protection and the 200k `--autocompact` window.
/// Later launch experiments append fields here, with [`Default`] leaving
/// existing call sites on the control path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, bon::Builder)]
pub struct LaunchOptions {
    /// Runtime native admission switches used when spawning or resuming a worker.
    pub boundary_control: Option<crate::BoundaryControlOptions>,
    /// Skip the local pre-push checkleft gate (`ci_as_checkleft` experiment):
    /// omit the PreToolUse checkleft push guard, update the generated agent
    /// rules preamble so it does not require pre-push `checkleft run`, and
    /// export [`CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV`] on the worker so cube's
    /// push path skips the gate for this run only. `false` (the default) keeps
    /// every pre-push checkleft gate enforced.
    #[builder(default)]
    pub skip_prepush_checkleft_gate: bool,
    /// Write the read-only Haiku exploration subagent definition into the
    /// workspace's `.claude/agents/` directory for treated Claude Standard
    /// workers (`exploration_subagent` experiment). `false` (the default)
    /// omits it and cleans up any stale copy from a previous run.
    #[builder(default)]
    pub exploration_subagent: bool,
    /// Whether Claude workers pass `--autocompact 200k` or omit `--autocompact`.
    /// Defaults to [`AutoCompactWindow::Limit200k`]; project-design launches set
    /// [`AutoCompactWindow::ClaudeDefault`].
    #[builder(default)]
    pub auto_compact_window: AutoCompactWindow,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_uses_claude_default_and_implementation_revision_and_review_keep_200k() {
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::ProjectDesign),
            AutoCompactWindow::ClaudeDefault
        );
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::TaskImplementation),
            AutoCompactWindow::Limit200k
        );
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::RevisionImplementation),
            AutoCompactWindow::Limit200k
        );
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::PrReview),
            AutoCompactWindow::Limit200k
        );
    }
}
