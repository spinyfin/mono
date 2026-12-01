//! PreToolUse guards armed by the token-consumption launch experiments
//! `ranged_reads` and `ci_watch_guard`.
//!
//! Unlike the safety guards (path guard, git-store guard, checkleft push
//! guard) these are efficiency nudges, and they are armed only for treated
//! Standard workers: the runner turns the experiment arms into plain
//! [`crate::LaunchOptions`] booleans, the engine materialises a script for each
//! one that is on, and [`hook_entries`] turns the script paths into Claude
//! settings hook entries. Neither script knows about experiments, and both
//! fail OPEN on a payload they cannot read, unlike the safety guards.
//!
//! - `read_range_guard.py` refuses a whole-file `Read` of a file over 350
//!   lines (a `Read` carrying both `offset` and `limit` always passes) and
//!   tells the worker to locate the lines with a line-numbered search first.
//! - `ci_watch_guard.py` refuses `gh pr checks --watch` and `gh run watch`,
//!   because the engine watches CI for the worker's PR.

use std::path::{Path, PathBuf};

use boss_ssh_transport::shell_quote;

/// Source of the ranged-read gate (PreToolUse hook on `Read`).
pub const READ_RANGE_GUARD_SCRIPT: &str = include_str!("read_range_guard.py");

/// Filename the ranged-read gate is materialised under. Stable so hook
/// commands can be recognised by it.
pub const READ_RANGE_GUARD_SCRIPT_NAME: &str = "boss-read-range-guard.py";

/// Source of the CI-watch gate (PreToolUse hook on `Bash`).
pub const CI_WATCH_GUARD_SCRIPT: &str = include_str!("ci_watch_guard.py");

/// Filename the CI-watch gate is materialised under.
pub const CI_WATCH_GUARD_SCRIPT_NAME: &str = "boss-ci-watch-guard.py";

/// Environment variable Claude reads for the most tokens one `Read` may
/// return (its default is 25,000).
pub const READ_OUTPUT_CAP_ENV: &str = "CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS";

/// Per-read output cap a `ranged_reads`-treated launch sets: a backstop for
/// reads the line-count gate cannot see (a short file with very long lines).
pub const RANGED_READS_OUTPUT_TOKEN_CAP: u32 = 10_000;

/// Absolute paths of the materialised guard scripts to arm. A `None` entry
/// leaves that guard out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExperimentGuardScripts {
    /// The ranged-read gate, when `ranged_reads` is on for this launch.
    pub read_range: Option<PathBuf>,
    /// The CI-watch gate, when `ci_watch_guard` is on for this launch.
    pub ci_watch: Option<PathBuf>,
}

fn python_hook_command(script: &Path) -> String {
    format!("python3 {}", shell_quote(&script.display().to_string()))
}

/// The `PreToolUse` hook entries for `scripts`. Standard workers only: any
/// other worker kind gets none, whatever the scripts say, because a reviewer
/// has no use for the CI-watch rule and must read whole files.
pub fn hook_entries(is_standard_worker: bool, scripts: &ExperimentGuardScripts) -> Vec<serde_json::Value> {
    if !is_standard_worker {
        return Vec::new();
    }
    let mut hooks = Vec::new();
    if let Some(script) = &scripts.read_range {
        hooks.push(serde_json::json!({
            "matcher": "Read",
            "hooks": [{"type": "command", "command": python_hook_command(script)}],
        }));
    }
    if let Some(script) = &scripts.ci_watch {
        hooks.push(serde_json::json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": python_hook_command(script)}],
        }));
    }
    hooks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn both() -> ExperimentGuardScripts {
        ExperimentGuardScripts {
            read_range: Some(PathBuf::from("/tmp/s/boss-read-range-guard.py")),
            ci_watch: Some(PathBuf::from("/tmp/s/boss-ci-watch-guard.py")),
        }
    }

    #[test]
    fn standard_worker_gets_a_hook_per_script() {
        let hooks = hook_entries(true, &both());
        assert_eq!(hooks.len(), 2, "{hooks:?}");
        assert_eq!(hooks[0]["matcher"], "Read");
        assert_eq!(
            hooks[0]["hooks"][0]["command"],
            "python3 '/tmp/s/boss-read-range-guard.py'"
        );
        assert_eq!(hooks[1]["matcher"], "Bash");
        assert_eq!(
            hooks[1]["hooks"][0]["command"],
            "python3 '/tmp/s/boss-ci-watch-guard.py'"
        );
    }

    #[test]
    fn missing_scripts_leave_their_guard_out() {
        let only_read = ExperimentGuardScripts {
            ci_watch: None,
            ..both()
        };
        let hooks = hook_entries(true, &only_read);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["matcher"], "Read");
        assert!(hook_entries(true, &ExperimentGuardScripts::default()).is_empty());
    }

    #[test]
    fn non_standard_workers_get_none() {
        assert!(hook_entries(false, &both()).is_empty());
    }
}
