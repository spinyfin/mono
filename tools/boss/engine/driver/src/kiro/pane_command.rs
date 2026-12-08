//! Interactive pane command for a Kiro V3 worker.
//!
//! Wraps `kiro-cli chat --v3` inside the shared PTY brief launcher
//! (`initial-prompt.py`) and the strict allow-list environment wrapper
//! (`kiro-exec.py`). Always passes `--trust-workspace`, `--agent boss-worker`,
//! and `--trust-tools=` (empty); never passes a trust-all flag or puts the
//! work brief in `argv`. When the model advertises a ladder, effort is
//! established in-session via `/effort <level>` inside `PreBriefGateRunner`
//! and confirmed in `session.json` before the brief is released. Amazon Ergo
//! has no picker: the gate sends no `/effort` and records effort as unsupported.

use std::path::Path;

use boss_ssh_transport::shell_quote;

use super::environment::KiroProcessEnvironment;
use super::profile::AGENT_PROFILE_NAME;

pub(super) fn build_kiro_pane_command(
    environment: &KiroProcessEnvironment,
    control_dir: &Path,
    model: &str,
    resume_session_id: Option<&str>,
) -> String {
    let exec_wrapper = control_dir.join("kiro-exec.py");
    let mut command = String::from("python3 -I ");
    command.push_str(&shell_quote(&exec_wrapper.display().to_string()));
    command.push(' ');
    command.push_str(&shell_quote(&environment.kiro_binary().display().to_string()));
    command.push_str(" chat --v3 --trust-workspace --agent ");
    command.push_str(&shell_quote(AGENT_PROFILE_NAME));
    command.push_str(" --trust-tools= --model ");
    command.push_str(&shell_quote(model));
    if let Some(resume_id) = resume_session_id.filter(|id| !id.is_empty()) {
        command.push_str(" --resume-id ");
        command.push_str(&shell_quote(resume_id));
    }
    command.push('\n');
    crate::initial_prompt::launcher_command(&shell_quote(&control_dir.display().to_string()), &command)
}
