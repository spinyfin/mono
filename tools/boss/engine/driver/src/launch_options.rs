use boss_protocol::ExecutionKind;

/// Window Claude workers pass as `--autocompact`, except project-design
/// workers which use [`CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW`]. Compact
/// instructions in the worker rules match either value.
pub const CLAUDE_WORKER_AUTO_COMPACT_WINDOW: &str = "200k";

/// Window Claude `project_design` workers pass as `--autocompact`. Complex
/// designs hold more research at once than a 200k window leaves room for.
pub const CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW: &str = "400k";

/// Choose the Claude `--autocompact` window for an execution kind.
pub fn claude_auto_compact_window_for(kind: &ExecutionKind) -> &'static str {
    match kind {
        ExecutionKind::ProjectDesign => CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW,
        _ => CLAUDE_WORKER_AUTO_COMPACT_WINDOW,
    }
}

/// Map a wire or recorded window token onto one of the named constants.
/// Unknown values fail closed to the 200k default.
pub fn claude_auto_compact_window_from_value(value: &str) -> &'static str {
    if value == CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW {
        CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW
    } else {
        CLAUDE_WORKER_AUTO_COMPACT_WINDOW
    }
}

/// Plain launch knobs the runner builds from a launch's experiment arms
/// and execution kind, and hands to the driver. Drivers never see an
/// experiment key: they apply these options. Defaults include Claude's
/// unattended-launch protection and the 200k `--autocompact` window.
/// Later launch experiments append fields here, with [`Default`] leaving
/// existing call sites on the control path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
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
    /// Window Claude workers pass as `--autocompact`. Defaults to
    /// [`CLAUDE_WORKER_AUTO_COMPACT_WINDOW`]; project-design launches set
    /// [`CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW`].
    #[builder(default = CLAUDE_WORKER_AUTO_COMPACT_WINDOW)]
    pub auto_compact_window: &'static str,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            boundary_control: None,
            skip_prepush_checkleft_gate: false,
            exploration_subagent: false,
            auto_compact_window: CLAUDE_WORKER_AUTO_COMPACT_WINDOW,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_uses_400k_and_implementation_revision_and_review_keep_200k() {
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::ProjectDesign),
            CLAUDE_DESIGN_WORKER_AUTO_COMPACT_WINDOW
        );
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::TaskImplementation),
            CLAUDE_WORKER_AUTO_COMPACT_WINDOW
        );
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::RevisionImplementation),
            CLAUDE_WORKER_AUTO_COMPACT_WINDOW
        );
        assert_eq!(
            claude_auto_compact_window_for(&ExecutionKind::PrReview),
            CLAUDE_WORKER_AUTO_COMPACT_WINDOW
        );
    }
}
