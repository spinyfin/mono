//! A spawn permit closes the fork-to-journal crash window.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use workspace_procs::{Scope, SystemWorkspaceProcessTable, WorkspaceProcessTable};

use crate::ownership::{Identity, Journal, Record, durable_write, now_ms};

const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const HEARTBEAT_INTERVAL_MS: u64 = 1_000;
/// The only supervisor variables that setup, build and tool commands receive.
const INHERITED_ENV: [&str; 5] = ["PATH", "USER", "LANG", "TMPDIR", "DEVELOPER_DIR"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The complete child environment, apart from a service-owned `HOME`
    /// supplied when this has none.
    pub env: BTreeMap<String, String>,
}

impl Spec {
    pub fn new(program: impl Into<PathBuf>, cwd: &Path, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|s| (*s).into()).collect(),
            cwd: cwd.into(),
            env: INHERITED_ENV
                .iter()
                .filter_map(|name| Some(((*name).into(), std::env::var(name).ok()?)))
                .collect(),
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
    command.env_clear().envs(spec.env).env_remove("BOSS_EVENTS_SOCKET");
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

    pub fn output(&self, journal: &Journal, record: &mut Record, mut spec: Spec, deadline: u64) -> Result<Output> {
        ensure_admitted(journal, record)?;
        if !spec.env.contains_key("HOME") {
            // Persistent and outside every job: host cache configuration lives here.
            let home = record.pool.parent().context("pool needs a parent")?.join("home");
            fs::create_dir_all(&home)?;
            spec.env.insert("HOME".into(), home.to_string_lossy().into_owned());
        }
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
        let program = spec.program;
        match supervise(&mut child, journal, record, &spec_path, &program, deadline) {
            Ok(status) => Ok(Output {
                status,
                stdout: fs::read(stdout_path)?,
                stderr: fs::read(stderr_path)?,
            }),
            Err(error) => {
                terminate(&mut child);
                Err(error)
            }
        }
    }
}

fn ensure_admitted(journal: &Journal, record: &Record) -> Result<()> {
    // Cleanup must still run for a quarantined job; forward effects must not.
    if record.cleanup_deadline_ms.is_none() {
        journal.ensure_not_quarantined()?;
    }
    Ok(())
}

/// Permit the gated child to run, then follow it until it exits.
fn supervise(
    child: &mut Child,
    journal: &Journal,
    record: &mut Record,
    spec_path: &Path,
    program: &Path,
    deadline: u64,
) -> Result<ExitStatus> {
    let table = SystemWorkspaceProcessTable;
    let identity = Identity::from(&table.snapshot(child.id() as i32)?);
    record.processes.push(identity.clone());
    journal.save(record)?;
    durable_write(&spec_path.with_extension("permit"), &serde_json::to_vec(&identity)?)?;
    let stdout_path = spec_path.with_extension("stdout");
    let stderr_path = spec_path.with_extension("stderr");
    loop {
        let status = child.try_wait()?;
        // Retain descendant identities while their parent still exists;
        // subsequent reparenting or chdir must not erase their ownership.
        let before = record.processes.clone();
        let scan = workspace_procs::scan(&table, &record.scope())?;
        for owned in scan.owned {
            let identity = Identity::from(&owned.process);
            if !record.processes.contains(&identity) {
                record.processes.push(identity);
            }
        }
        record.prune_exited(&table);
        if record.processes != before || now_ms().saturating_sub(record.heartbeat_ms) >= HEARTBEAT_INTERVAL_MS {
            record.heartbeat_ms = now_ms();
            journal.save(record)?;
        }
        ensure!(
            fs::metadata(&stdout_path)?.len() <= MAX_LOG_BYTES && fs::metadata(&stderr_path)?.len() <= MAX_LOG_BYTES,
            "command log limit exceeded"
        );
        if let Some(status) = status {
            return Ok(status);
        }
        ensure!(now_ms() < deadline, "{} exceeded absolute deadline", program.display());
        ensure_admitted(journal, record)?;
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Bounded TERM then KILL of a child that will not be followed any further.
/// It is not yet waited on, so its PID cannot have been reused.
fn terminate(child: &mut Child) {
    let table = SystemWorkspaceProcessTable;
    if let Ok(live) = table.snapshot(child.id() as i32) {
        let scope = Scope::default().with_root(&live);
        if let Err(error) = workspace_procs::reap(&table, &scope, Duration::from_secs(2)) {
            eprintln!("terminate {}: {error}", live.pid);
        }
    }
    let _ = child.kill();
    let bound = now_ms() + 2_000;
    while matches!(child.try_wait(), Ok(None)) && now_ms() < bound {
        std::thread::sleep(Duration::from_millis(10));
    }
}
