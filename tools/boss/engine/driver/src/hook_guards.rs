//! Shared canonical guard chain and executable installation for hook adapters.
use crate::ToolUseInterceptionConfig;
use crate::claude::{
    BOSS_LAUNCH_GUARD_COMMAND, REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND, REVISION_PR_GUARD_COMMAND,
    pr_redirect_guard_command,
};
use anyhow::Context;
use boss_ssh_transport::shell_quote;
use std::{fs, path::Path};
/// A canonical Boss guard command and its tool matcher, shared by adapters.
pub(crate) struct Guard {
    pub command: String,
    pub matcher: &'static str,
    /// Execution bound in seconds. Checkleft needs its longer build bound.
    pub timeout_sec: Option<u64>,
    /// Run once on the combined command forms instead of on each inspection pass.
    pub run_once: bool,
}

/// The five Boss `PreToolUse` guard commands, unchanged from Claude's. Order
/// matches `claude::ClaudeDriver::tool_use_interception_wiring` exactly.
/// Guards are omitted per the same rules Claude/Codex use (path guard +
/// checkleft guard need their materialised script path; PR-redirect +
/// checkleft are Standard-worker-only; revision guard is revision-only) —
/// the Boss-launch guard is the only one that is always present, so this
/// never returns empty as long as `config` reaches this function at all.
pub(crate) fn guard_commands(config: &ToolUseInterceptionConfig) -> Vec<Guard> {
    guard_commands_with_path_env(config, &[])
}

/// Same chain as [`guard_commands`], with extra `NAME=value` assignments on
/// the path-guard command itself. Callers that need an additional trusted
/// root (agy's conversation scratch) pass it here so it cannot land on a
/// different guard if the chain grows.
pub(crate) fn guard_commands_with_path_env(
    config: &ToolUseInterceptionConfig,
    path_env: &[(&str, &str)],
) -> Vec<Guard> {
    let mut out = Vec::new();

    // 1. Path guard (data-dir sandbox). Matcher `*`: it inspects
    //    file_path/notebook_path/path on every tool, not just Bash.
    if let (Some(data_dir), Some(guard_script)) = (&config.data_dir, &config.path_guard_script) {
        let mut assignments: Vec<String> = path_env
            .iter()
            .map(|(name, value)| format!("{name}={}", shell_quote(value)))
            .collect();
        assignments.push(format!(
            "BOSS_DATA_DIR={dir}",
            dir = shell_quote(&data_dir.display().to_string()),
        ));
        out.push(Guard {
            command: format!(
                "{env} python3 {script}",
                env = assignments.join(" "),
                script = shell_quote(&guard_script.display().to_string()),
            ),
            matcher: "*",
            timeout_sec: None,
            run_once: false,
        });
    }

    // 1b. Shared-source-store write gate (every local worker kind). Same
    //     script and hook-command shape as Claude; the adapter canonicalises
    //     Grok's payload into the Claude dialect the script reads.
    if let Some(guard_script) = &config.git_store_guard_script {
        out.push(Guard {
            command: crate::git_store_guard::hook_command(guard_script, config.workspace_path.as_deref()),
            matcher: "Bash",
            timeout_sec: None,
            run_once: false,
        });
    }

    // 2. Boss-launch guard. Always on, all workers.
    out.push(Guard {
        command: BOSS_LAUNCH_GUARD_COMMAND.to_owned(),
        matcher: "Bash",
        timeout_sec: None,
        run_once: false,
    });

    // 2b. GitHub repository settings & administration write guard. Armed for
    //     all workers; controlled at runtime by `github_repo_admin_guard` via
    //     `BOSS_FEATURE_FLAGS_PATH` pointing at the resolved feature-flags file.
    out.push(Guard {
        command: crate::github_repo_admin_guard::hook_command(config.feature_flags_path.as_deref()),
        matcher: "Bash",
        timeout_sec: None,
        run_once: false,
    });

    // 3. PR-redirect guard. Standard workers only (local + remote).
    if config.is_standard_worker {
        out.push(Guard {
            command: pr_redirect_guard_command(config.is_revision),
            matcher: "Bash",
            timeout_sec: None,
            run_once: false,
        });
    }

    // 4. Checkleft push guard. Local Standard workers only.
    if config.is_standard_worker
        && let Some(checkleft_script) = &config.checkleft_guard_script
    {
        out.push(Guard {
            command: format!(
                "python3 {script}",
                script = shell_quote(&checkleft_script.display().to_string())
            ),
            matcher: "Bash",
            timeout_sec: Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS),
            run_once: true,
        });
    }

    // 5. Reviewer static-analysis guard. The shared Claude command is run by
    // Grok's adapter and Antigravity, so these harnesses enforce the same command policy.
    if config.is_reviewer {
        out.push(Guard {
            command: REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND.to_owned(),
            matcher: "Bash",
            timeout_sec: None,
            run_once: false,
        });
    }

    // 6. Revision PR guard.
    if config.is_revision {
        out.push(Guard {
            command: REVISION_PR_GUARD_COMMAND.to_owned(),
            matcher: "Bash",
            timeout_sec: None,
            run_once: false,
        });
    }

    if config.is_review_guide {
        out.push(Guard {
            command: format!(
                "python3 -c {}",
                shell_quote(&crate::codex::codex_review_guide_guard_script())
            ),
            matcher: ".*",
            timeout_sec: None,
            run_once: false,
        });
    }
    if config.is_standard_worker && !config.disable_ci_polling_guard {
        out.push(Guard {
            command: crate::experiment_guards::ci_watch_guard_command(),
            matcher: "Bash",
            timeout_sec: None,
            run_once: false,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_polling_guard_is_omitted_from_shared_chain_when_disabled() {
        let mut config = ToolUseInterceptionConfig {
            feature_flags_path: None,
            data_dir: None,
            path_guard_script: None,
            checkleft_guard_script: None,
            git_store_guard_script: None,
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: Some("run-1".to_owned()),
            workspace_path: None,
        };
        assert!(
            guard_commands(&config)
                .iter()
                .any(|g| g.command.contains("polls GitHub for CI")),
            "default Standard worker includes the CI polling guard"
        );
        config.disable_ci_polling_guard = true;
        assert!(
            !guard_commands(&config)
                .iter()
                .any(|g| g.command.contains("polls GitHub for CI")),
            "disable_ci_polling_guard omits the CI polling guard from the shared chain"
        );
    }
}

pub(crate) fn write_executable(path: &Path, body: &str) -> anyhow::Result<()> {
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).with_context(|| format!("chmod +x {}", path.display()))?;
    }
    Ok(())
}

impl ToolUseInterceptionConfig {
    pub fn from_permission_input(input: &crate::PermissionInput) -> Self {
        ToolUseInterceptionConfig {
            feature_flags_path: if input.is_remote {
                None
            } else {
                input.feature_flags_path.clone()
            },
            data_dir: if input.is_remote {
                None
            } else {
                input.events_socket_path.parent().map(|p| p.to_path_buf())
            },
            path_guard_script: if input.is_remote {
                None
            } else {
                input.path_guard_script.clone()
            },
            checkleft_guard_script: if input.is_remote {
                None
            } else {
                input.checkleft_guard_script.clone()
            },
            git_store_guard_script: if input.is_remote {
                None
            } else {
                input.git_store_guard_script.clone()
            },
            is_revision: input.execution_kind == "revision_implementation"
                || input.task_kind.as_deref() == Some("revision"),
            is_standard_worker: input.worker_kind == crate::WorkerKind::Standard,
            is_reviewer: input.worker_kind == crate::WorkerKind::Reviewer,
            is_review_guide: input.worker_kind == crate::WorkerKind::ReviewGuide,
            disable_ci_polling_guard: input.disable_ci_polling_guard,
            run_id: Some(input.run_id.clone()),
            workspace_path: Some(input.workspace_path.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_polling_guard_is_omitted_from_shared_chain_when_disabled() {
        let mut config = ToolUseInterceptionConfig {
            feature_flags_path: None,
            data_dir: None,
            path_guard_script: None,
            checkleft_guard_script: None,
            git_store_guard_script: None,
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: Some("run-1".to_owned()),
            workspace_path: None,
        };
        assert!(
            guard_commands(&config)
                .iter()
                .any(|g| g.command.contains("polls GitHub for CI")),
            "default Standard worker includes the CI polling guard"
        );
        config.disable_ci_polling_guard = true;
        assert!(
            !guard_commands(&config)
                .iter()
                .any(|g| g.command.contains("polls GitHub for CI")),
            "disable_ci_polling_guard omits the CI polling guard from the shared chain"
        );
    }
}
