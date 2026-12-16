//! A spawn permit closes the fork-to-journal crash window.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use workspace_procs::{SystemWorkspaceProcessTable, WorkspaceProcessTable};

use crate::ownership::{Identity, Journal, Record, durable_write, now_ms};

const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub clean_env: bool,
}

impl Spec {
    pub fn new(program: impl Into<PathBuf>, cwd: &Path, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|s| (*s).into()).collect(),
            cwd: cwd.into(),
            env: BTreeMap::new(),
            clean_env: false,
        }
    }
}

/// Only this helper performs exec. Before the permit exists it cannot run
/// source code, change directory, or create descendants. Its cwd identifies it
/// even if the supervisor dies immediately after spawn.
pub fn exec_owned(spec_path: &Path) -> Result<()> {
    let permit = spec_path.with_extension("permit");
    let expires = now_ms() + 30_000;
    while !permit.exists() {
        ensure!(now_ms() < expires, "launch permit was never committed");
        std::thread::sleep(Duration::from_millis(10));
    }
    let expected: Identity = serde_json::from_slice(&fs::read(permit)?)?;
    let table = SystemWorkspaceProcessTable;
    ensure!(
        Identity::from(&table.snapshot(table.own_pid())?) == expected,
        "launch identity mismatch"
    );
    let spec: Spec = serde_json::from_slice(&fs::read(spec_path)?)?;
    let mut command = Command::new(spec.program);
    command.args(spec.args).current_dir(spec.cwd);
    if spec.clean_env {
        command.env_clear();
    }
    command.envs(spec.env).env_remove("BOSS_EVENTS_SOCKET");
    Err(command.exec().into())
}

pub struct Commands {
    pub helper: PathBuf,
}

impl Commands {
    pub fn run(&self, journal: &Journal, record: &mut Record, spec: Spec, deadline: u64) -> Result<String> {
        let program = spec.program.clone();
        let output = self.output(journal, record, spec, deadline)?;
        ensure!(
            output.status.success(),
            "{} exited {}; log: {}/control/{}.stderr",
            program.display(),
            output.status,
            journal.root.display(),
            record.command_sequence
        );
        String::from_utf8(output.stdout).context("command output is not UTF-8")
    }

    pub fn output(&self, journal: &Journal, record: &mut Record, spec: Spec, deadline: u64) -> Result<Output> {
        record.command_sequence += 1;
        let control = journal.root.join("control");
        let stem = control.join(record.command_sequence.to_string());
        let spec_path = stem.with_extension("json");
        journal.before(record, &format!("command {}", record.command_sequence))?;
        fs::create_dir_all(&control)?;
        durable_write(&spec_path, &serde_json::to_vec(&spec)?)?;
        let stdout_path = stem.with_extension("stdout");
        let stderr_path = stem.with_extension("stderr");
        let mut command = Command::new(&self.helper);
        command
            .arg("exec-owned")
            .arg(&spec_path)
            .current_dir(&control)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout_path)?)
            .stderr(File::create(&stderr_path)?);
        let mut child = process_runner::retry_on_etxtbsy(|| command.spawn())?;
        let identity = Identity::from(&SystemWorkspaceProcessTable.snapshot(child.id() as i32)?);
        record.processes.push(identity.clone());
        journal.save(record)?;
        durable_write(&spec_path.with_extension("permit"), &serde_json::to_vec(&identity)?)?;
        loop {
            // Retain descendant identities while their parent still exists;
            // subsequent reparenting or chdir must not erase their ownership.
            let scan = workspace_procs::scan(&SystemWorkspaceProcessTable, &record.scope())?;
            for owned in scan.owned {
                let identity = Identity::from(&owned.process);
                if !record.processes.contains(&identity) {
                    record.processes.push(identity);
                }
            }
            journal.save(record)?;
            if let Some(status) = child.try_wait()? {
                ensure!(
                    fs::metadata(&stdout_path)?.len() <= MAX_LOG_BYTES,
                    "command output limit exceeded"
                );
                ensure!(
                    fs::metadata(&stderr_path)?.len() <= MAX_LOG_BYTES,
                    "command log limit exceeded"
                );
                return Ok(Output {
                    status,
                    stdout: fs::read(stdout_path)?,
                    stderr: fs::read(stderr_path)?,
                });
            }
            ensure!(
                now_ms() < deadline,
                "{} exceeded absolute deadline",
                spec.program.display()
            );
            ensure!(
                fs::metadata(&stdout_path)?.len() <= MAX_LOG_BYTES
                    && fs::metadata(&stderr_path)?.len() <= MAX_LOG_BYTES,
                "command log limit exceeded"
            );
            record.heartbeat_ms = now_ms();
            journal.save(record)?;
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
