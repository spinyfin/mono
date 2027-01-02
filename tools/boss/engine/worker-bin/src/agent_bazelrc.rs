//! Quiet, CI-matching Bazel flags for Boss workers.
//!
//! A repository opts in by putting `try-import %workspace%/.boss-agent.bazelrc`
//! in its `.bazelrc` next to a `--config=agent` definition. When the engine
//! spawns a worker in such a checkout it writes `common --config=agent` to that
//! ignored file, so only worker Bazel invocations pick the config up; human
//! checkouts never have the file. A repository that has not opted in is left
//! untouched, because an unreferenced file would only show up as an untracked
//! change.
//!
//! Agy and Grok workers also get a generated scoped `~/.bazelrc`
//! (`boss_engine_driver::scoped_home`). That file only `try-import`s the host
//! `~/.bazelrc`, so it carries no agent config and this file is the single
//! place the config is applied.

use std::io;
use std::path::{Path, PathBuf};

/// Workspace-relative name of the engine-written rc file.
pub const AGENT_BAZELRC_NAME: &str = ".boss-agent.bazelrc";

const AGENT_BAZELRC_CONTENTS: &str = "# Written by the Boss engine when it spawns a worker; do not edit or commit.\n\
     # Remove the `agent_bazel_config` feature flag override or turn the flag off to stop writing it.\n\
     common --config=agent\n";

/// True when the workspace's root `.bazelrc` imports [`AGENT_BAZELRC_NAME`].
pub fn workspace_imports_agent_bazelrc(workspace: &Path) -> bool {
    std::fs::read_to_string(workspace.join(".bazelrc"))
        .ok()
        .is_some_and(|text| rc_imports_agent_bazelrc(&text))
}

fn rc_imports_agent_bazelrc(text: &str) -> bool {
    text.lines().any(|raw| {
        let code = raw.split_once('#').map_or(raw, |(code, _)| code);
        let mut words = code.split_whitespace();
        matches!(words.next(), Some("try-import" | "import"))
            && words.next().is_some_and(|path| path.ends_with(AGENT_BAZELRC_NAME))
    })
}

/// What [`sync_agent_bazelrc`] did, for logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentBazelrcOutcome {
    /// The file was written (or already held the right contents).
    Written(PathBuf),
    /// The file was removed.
    Removed(PathBuf),
    /// Nothing to write and nothing stale to remove.
    Absent,
}

/// Write the agent rc file when `enabled` and the workspace opted in; otherwise
/// remove a stale one. A failure to remove or write is returned so the caller
/// can log it; it must never block a spawn.
pub fn sync_agent_bazelrc(workspace: &Path, enabled: bool) -> io::Result<AgentBazelrcOutcome> {
    sync_agent_bazelrc_with_priority(workspace, enabled, "medium")
}

/// Set priority only for newly launched high/critical workers; rewriting clears
/// a previous lease owner's boost. Explicit command-line flags still win.
pub fn sync_agent_bazelrc_with_priority(
    workspace: &Path,
    enabled: bool,
    priority: &str,
) -> io::Result<AgentBazelrcOutcome> {
    let mut contents = AGENT_BAZELRC_CONTENTS.to_owned();
    if matches!(priority, "high" | "critical") {
        contents.push_str("build --remote_execution_priority=3\n");
    }
    let path = workspace.join(AGENT_BAZELRC_NAME);
    if enabled && workspace_imports_agent_bazelrc(workspace) {
        if std::fs::read_to_string(&path).ok().as_deref() != Some(contents.as_str()) {
            std::fs::write(&path, contents)?;
        }
        return Ok(AgentBazelrcOutcome::Written(path));
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(AgentBazelrcOutcome::Removed(path)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(AgentBazelrcOutcome::Absent),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTED_IN_RC: &str = "build --jobs=4\ntry-import %workspace%/.boss-agent.bazelrc\n";

    fn workspace(rc: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(rc) = rc {
            std::fs::write(dir.path().join(".bazelrc"), rc).unwrap();
        }
        dir
    }

    fn agent_rc(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(AGENT_BAZELRC_NAME)
    }

    #[test]
    fn priority_boost_is_replaced_on_workspace_reuse() {
        let dir = workspace(Some(OPTED_IN_RC));
        for priority in ["high", "critical", "medium", "low"] {
            sync_agent_bazelrc_with_priority(dir.path(), true, priority).unwrap();
            let contents = std::fs::read_to_string(agent_rc(&dir)).unwrap();
            assert_eq!(
                contents.contains("build --remote_execution_priority=3"),
                matches!(priority, "high" | "critical")
            );
        }
    }

    #[test]
    fn enabled_flag_writes_the_agent_config_for_an_opted_in_workspace() {
        let dir = workspace(Some(OPTED_IN_RC));
        let outcome = sync_agent_bazelrc(dir.path(), true).unwrap();
        assert_eq!(outcome, AgentBazelrcOutcome::Written(agent_rc(&dir)));
        let written = std::fs::read_to_string(agent_rc(&dir)).unwrap();
        assert!(written.lines().any(|line| line == "common --config=agent"), "{written}");
    }

    #[test]
    fn writing_twice_is_idempotent() {
        let dir = workspace(Some(OPTED_IN_RC));
        sync_agent_bazelrc(dir.path(), true).unwrap();
        let first = std::fs::read_to_string(agent_rc(&dir)).unwrap();
        sync_agent_bazelrc(dir.path(), true).unwrap();
        assert_eq!(std::fs::read_to_string(agent_rc(&dir)).unwrap(), first);
    }

    #[test]
    fn disabled_flag_removes_a_stale_file() {
        let dir = workspace(Some(OPTED_IN_RC));
        sync_agent_bazelrc(dir.path(), true).unwrap();
        let outcome = sync_agent_bazelrc(dir.path(), false).unwrap();
        assert_eq!(outcome, AgentBazelrcOutcome::Removed(agent_rc(&dir)));
        assert!(!agent_rc(&dir).exists());
    }

    #[test]
    fn disabled_flag_with_no_file_is_a_no_op() {
        let dir = workspace(Some(OPTED_IN_RC));
        assert_eq!(
            sync_agent_bazelrc(dir.path(), false).unwrap(),
            AgentBazelrcOutcome::Absent
        );
        assert!(!agent_rc(&dir).exists());
    }

    #[test]
    fn workspace_that_has_not_opted_in_gets_no_file() {
        for rc in [
            None,
            Some("build --jobs=4\n"),
            Some("# try-import %workspace%/.boss-agent.bazelrc\n"),
        ] {
            let dir = workspace(rc);
            assert_eq!(
                sync_agent_bazelrc(dir.path(), true).unwrap(),
                AgentBazelrcOutcome::Absent
            );
            assert!(!agent_rc(&dir).exists(), "rc: {rc:?}");
        }
    }

    #[test]
    fn workspace_that_dropped_the_import_loses_a_stale_file() {
        let dir = workspace(Some("build --jobs=4\n"));
        std::fs::write(agent_rc(&dir), "common --config=agent\n").unwrap();
        let outcome = sync_agent_bazelrc(dir.path(), true).unwrap();
        assert_eq!(outcome, AgentBazelrcOutcome::Removed(agent_rc(&dir)));
    }
}
