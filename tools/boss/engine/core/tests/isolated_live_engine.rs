//! Shared isolated-engine launcher for live ACP tests.
//!
//! `env_clear`, `--socket-path`, private tmux PATH prefix, and the pinned
//! ACP adapter / Claude / agent-host runfiles. Callers add extra PATH
//! prefixes or env (for example `BOSS_BIN_DIR`) before spawn.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub fn runfile(key: &str) -> PathBuf {
    std::fs::canonicalize(std::env::var(key).unwrap()).unwrap()
}

pub struct IsolatedEngine(pub std::process::Child);

impl IsolatedEngine {
    pub fn command(root: &Path, tmux: &Path, extra_path_prefixes: &[PathBuf]) -> std::process::Command {
        let adapter = boss_tmux::quote_for_shell(runfile("BOSS_CHAT_TEST_ADAPTER").to_str().unwrap());
        let path = std::env::join_paths(
            extra_path_prefixes
                .iter()
                .cloned()
                .chain(std::iter::once(tmux.parent().unwrap().to_path_buf()))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = std::process::Command::new(runfile("BOSS_CHAT_TEST_ENGINE"));
        command
            .env_clear()
            .env("HOME", std::env::var_os("HOME").unwrap())
            .env("PATH", path)
            .env("BOSS_DB_PATH", root.join("state.db"))
            .env("BOSS_ENGINE_CONTROL_TOKEN_PATH", root.join("control.json"))
            .env("BOSS_AGENT_HOST_BIN", runfile("BOSS_AGENT_HOST_BIN"))
            .env("CLAUDE_CODE_EXECUTABLE", runfile("CLAUDE_CODE_EXECUTABLE"))
            .env("BOSS_COORDINATOR_ACP_ADAPTER_CMD", adapter)
            .arg("--socket-path")
            .arg(root.join("engine.sock"))
            .current_dir(root)
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(root.join("engine-stderr.log")).unwrap());
        if let Some(token) = std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN") {
            command.env("CLAUDE_CODE_OAUTH_TOKEN", token);
        }
        command
    }

    pub fn start_with(
        root: &Path,
        tmux: &Path,
        extra_path_prefixes: &[PathBuf],
        extra_env: &[(&str, OsString)],
    ) -> Self {
        let mut command = Self::command(root, tmux, extra_path_prefixes);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        Self(command.spawn().unwrap())
    }
}

impl Drop for IsolatedEngine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
