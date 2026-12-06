//! PreToolUse guards armed by the token-consumption launch experiments
//! `ranged_reads` and `ci_watch_guard`.
//!
//! Unlike the safety guards (path guard, git-store guard, checkleft push
//! guard) these are efficiency nudges, and they are armed only for treated
//! Standard workers: the runner turns the experiment arms into plain
//! [`crate::LaunchOptions`] booleans, the engine materialises a script for each
//! one that is on, and [`hook_entries`] turns the script paths into Claude
//! settings hook entries. Neither script knows about experiments, and both
//! fail OPEN on a payload they cannot read. Their hook command also exits 0
//! when the script file is missing, unlike the safety guards.
//!
//! - `read_range_guard.py` refuses a whole-file `Read` of a file over 350
//!   lines (a `Read` carrying both `offset` and `limit`, a `pages` range, or a
//!   `.pdf`/`.ipynb` target always passes) and tells the worker to locate the
//!   lines with a line-numbered search first.
//! - `ci_watch_guard.py` refuses `gh pr checks --watch` and `gh run watch`,
//!   because the engine watches CI for the worker's PR.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use boss_ssh_transport::shell_quote;

/// Source of the ranged-read gate (PreToolUse hook on `Read`).
pub const READ_RANGE_GUARD_SCRIPT: &str = include_str!("read_range_guard.py");

/// Filename the ranged-read gate is materialised under. Stable so hook
/// commands can be recognised by it.
pub const READ_RANGE_GUARD_SCRIPT_NAME: &str = "boss-read-range-guard.py";

/// Source of the CI-watch gate (PreToolUse hook on `Bash`), with the shared
/// command tokenizer spliced in so grouping and wrapper stripping match the
/// other driver guards.
pub fn ci_watch_guard_script() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| crate::guard_python::with_command_tokenizer(include_str!("ci_watch_guard.py")))
}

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
    let quoted = shell_quote(&script.display().to_string());
    // Cost guards fail open: a missing content-addressed file must not become
    // Claude Code's PreToolUse exit 2 (a block). Safety guards keep the bare
    // `python3` form so a missing script still blocks.
    format!("[ -f {quoted} ] || exit 0; python3 {quoted}")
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
            "[ -f '/tmp/s/boss-read-range-guard.py' ] || exit 0; python3 '/tmp/s/boss-read-range-guard.py'"
        );
        assert_eq!(hooks[1]["matcher"], "Bash");
        assert_eq!(
            hooks[1]["hooks"][0]["command"],
            "[ -f '/tmp/s/boss-ci-watch-guard.py' ] || exit 0; python3 '/tmp/s/boss-ci-watch-guard.py'"
        );
    }

    #[test]
    fn ci_watch_script_reuses_the_shared_command_tokenizer() {
        let script = ci_watch_guard_script();
        assert!(script.contains("def command_records("), "tokenizer must be spliced in");
        assert!(
            script.contains("WRAPPER_VALUE_OPTIONS"),
            "wrapper option table must be spliced in"
        );
        assert!(
            script.contains("def strip_prefixes("),
            "prefix stripping must be spliced in"
        );
        assert!(
            !script.contains("# COMMAND_TOKENIZER_FRAGMENT"),
            "placeholder must not remain in the materialised script"
        );
        assert!(
            script.contains("def shell_nested_bodies("),
            "nested-shell body extractor must be spliced in"
        );
        assert!(
            !script.contains("# NESTED_SHELL_BODIES_FRAGMENT"),
            "nested-shell placeholder must not remain in the materialised script"
        );
    }

    #[test]
    fn ci_watch_script_blocks_a_watch_hidden_in_flock_script_or_su() {
        // `flock`/`script`/`su -c` consume the whole group as a wrapper prefix.
        // The gate must still inspect the nested body, not fail open.
        let script = ci_watch_guard_script();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CI_WATCH_GUARD_SCRIPT_NAME);
        std::fs::write(&path, script).unwrap();
        for command in [
            "flock -c 'gh run watch' lk",
            "flock lk -c 'gh pr checks --watch'",
            "script -q --command='gh pr checks --watch' out",
            "su -c 'gh run watch'",
            "find . -exec gh run watch \\;",
            "dash -c 'gh run watch'",
            "bash -c'gh pr checks --watch'",
            "bash --command 'gh run watch'",
        ] {
            let stdin = serde_json::json!({
                "tool_name": "Bash",
                "tool_input": {"command": command},
            })
            .to_string();
            let out = std::process::Command::new("python3")
                .arg(&path)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write as _;
                    child.stdin.as_mut().unwrap().write_all(stdin.as_bytes()).unwrap();
                    drop(child.stdin.take());
                    child.wait_with_output()
                })
                .unwrap();
            assert!(
                out.status.success(),
                "{command} exited {:?}\nstderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: serde_json::Value =
                serde_json::from_str(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
            assert_eq!(
                parsed["decision"].as_str().unwrap_or("missing"),
                "block",
                "{command}: {parsed}"
            );
        }
    }

    #[test]
    fn hook_command_fails_open_when_the_script_file_is_missing() {
        let script = PathBuf::from("/tmp/s/does-not-exist-boss-read-range-guard.py");
        let quoted = shell_quote(&script.display().to_string());
        let command = python_hook_command(&script);
        assert_eq!(command, format!("[ -f {quoted} ] || exit 0; python3 {quoted}"));
        let status = std::process::Command::new("sh")
            .args(["-c", &command])
            .status()
            .unwrap();
        assert_ne!(
            status.code(),
            Some(2),
            "a missing cost-guard script must not be Claude Code's blocking exit"
        );
        assert!(status.success(), "missing cost-guard script must fail open: {status:?}");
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
