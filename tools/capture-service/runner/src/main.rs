use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use capture_protocol::plan::{Capture, CapturePlan};
use capture_runner::NativeHost;
use capture_runner::command::Commands;
use capture_runner::driver::WindowHelper;
use capture_runner::ownership::{Identity, Journal, Phase, Record, durable_write, now_ms};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use workspace_procs::{SystemWorkspaceProcessTable, WorkspaceProcessTable};

#[derive(Parser)]
#[command(about = "Owned capture diagnostic and independent deadline watchdog")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Internal gated exec; no command may run before its identity is durable.
    #[command(hide = true)]
    ExecOwned { spec: PathBuf },
    /// Observe one job, or reconcile every job after a watchdog restart.
    Watch {
        #[arg(long)]
        job: PathBuf,
    },
    /// Operator recovery: rerun cleanup on one quarantined job.
    Recover {
        #[arg(long)]
        job: PathBuf,
    },
    /// Long-lived launchd watchdog for all jobs in a service-owned spool.
    WatchHost {
        #[arg(long)]
        service_root: PathBuf,
    },
    /// Build and capture once, then verify cleanup. Requires a preconfigured
    /// Cube repo in SERVICE_ROOT/cube; never uses the ordinary worker pool.
    RunOnce(Box<RunOnce>),
}

#[derive(Args)]
struct RunOnce {
    #[arg(long)]
    service_root: PathBuf,
    #[arg(long)]
    job: String,
    #[arg(long)]
    repo: String,
    #[arg(long)]
    revision: String,
    #[arg(long)]
    plan: PathBuf,
    #[arg(long, default_value_t = 7200)]
    deadline_seconds: u64,
    #[arg(long)]
    cube: PathBuf,
    #[arg(long)]
    bazel: PathBuf,
    #[arg(long)]
    jj: PathBuf,
    /// Installed signed window-capture helper. Window capture states fail
    /// without it.
    #[arg(long, requires = "capture_team_id")]
    capture_helper: Option<PathBuf>,
    /// Apple team id that must have signed the helper.
    #[arg(long, requires = "capture_helper")]
    capture_team_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Tools {
    cube: PathBuf,
    bazel: PathBuf,
    jj: PathBuf,
    #[serde(default)]
    window: Option<WindowHelper>,
}

fn host(journal: &Journal) -> Result<NativeHost> {
    let tools: Tools = serde_json::from_slice(&fs::read(journal.root.join("tools.json"))?)?;
    Ok(NativeHost {
        commands: Commands {
            helper: std::env::current_exe()?,
        },
        cube: tools.cube,
        bazel: tools.bazel,
        jj: tools.jj,
        bundle_tools: Default::default(),
        lsregister:
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
                .into(),
        window: tools.window,
    })
}

fn job_roots(root: &Path) -> Result<Vec<PathBuf>> {
    let dir = root.join("jobs");
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut roots = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            roots.push(entry.path());
        }
    }
    Ok(roots)
}

fn watch_job(root: &Path) -> Result<()> {
    let journal = Journal::existing(root)?;
    if journal.load().is_ok_and(|record| record.phase == Phase::Complete) {
        return Ok(());
    }
    capture_runner::watchdog::tick(&mut host(&journal)?, &journal, 30_000)?;
    Ok(())
}

/// The helper to use, refusing a plan that needs one which was not given.
fn window_helper(configured: Option<(PathBuf, String)>, plan: &CapturePlan) -> Result<Option<WindowHelper>> {
    let Some((path, team_id)) = configured else {
        ensure!(
            !plan
                .states
                .iter()
                .any(|state| matches!(state.capture, Capture::Window { .. })),
            "capture_helper_unavailable: window capture needs --capture-helper and --capture-team-id"
        );
        return Ok(None);
    };
    let helper = WindowHelper {
        path: fs::canonicalize(path).context("resolve --capture-helper")?,
        team_id,
        codesign: "/usr/bin/codesign".into(),
    };
    helper.requirement()?;
    Ok(Some(helper))
}

fn run_once(args: RunOnce) -> Result<()> {
    let RunOnce {
        service_root,
        job,
        repo,
        revision,
        plan,
        deadline_seconds,
        cube,
        bazel,
        jj,
        capture_helper,
        capture_team_id,
    } = args;
    ensure!(service_root.is_absolute(), "service root must be absolute");
    ensure!(
        !job.is_empty() && job.len() <= 128 && job.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid job key"
    );
    ensure!(
        revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()),
        "full commit SHA required"
    );
    ensure!(
        deadline_seconds > 0 && deadline_seconds <= 7200,
        "deadline must be 1..7200 seconds"
    );
    let plan = CapturePlan::decode(&fs::read(plan)?)?;
    let window = window_helper(capture_helper.zip(capture_team_id), &plan)?;
    fs::create_dir_all(&service_root)?;
    let service_root = fs::canonicalize(service_root)?;
    let admission = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(service_root.join("admission.lock"))?;
    admission.try_lock().context("host busy")?;
    for root in job_roots(&service_root)? {
        let journal = Journal::existing(root)?;
        journal.ensure_not_quarantined().context("host unavailable")?;
        ensure!(
            journal.load()?.phase == Phase::Complete,
            "host unavailable: incomplete or quarantined job {}",
            journal.root.display()
        );
    }
    let pool = fs::canonicalize(service_root.join("cube")).context("configure the service-owned Cube pool first")?;
    ensure!(pool == service_root.join("cube"), "service pool must not be a symlink");
    if let Some(existing) = std::env::var_os("CUBE_DATA_DIR") {
        ensure!(
            fs::canonicalize(existing).ok().as_ref() != Some(&pool),
            "refusing inherited worker Cube pool"
        );
    }
    // Resolve everything fallible before the job becomes visible.
    let tools = Tools {
        cube: fs::canonicalize(cube).context("resolve --cube")?,
        bazel: fs::canonicalize(bazel).context("resolve --bazel")?,
        jj: fs::canonicalize(jj).context("resolve --jj")?,
        window,
    };
    let table = SystemWorkspaceProcessTable;
    let supervisor = Identity::from(&table.snapshot(table.own_pid())?);
    let (journal, lock, mut record) = Journal::publish(&service_root, &job, |staging, root| {
        durable_write(&staging.join("tools.json"), &serde_json::to_vec(&tools)?)?;
        let deadline = now_ms() + deadline_seconds * 1000;
        Ok(Record {
            version: 1,
            owner: format!("capture/{job}"),
            repo,
            revision,
            pool,
            runtime: root.join("runtime"),
            output: root.join("output"),
            lease_requested: false,
            lease: None,
            output_roots: Vec::new(),
            processes: Vec::new(),
            reused_pids: Vec::new(),
            supervisor,
            launchd_labels: Vec::new(),
            bundles: Vec::new(),
            deadline_ms: deadline,
            phase_deadline_ms: deadline,
            heartbeat_ms: now_ms(),
            cleanup_deadline_ms: None,
            cleanup_retries: 0,
            phase: Phase::Preparing,
            pending: "start watchdog".into(),
            cleanup_progress: Vec::new(),
            failure: None,
            cleanup_failure: None,
            command_sequence: 0,
        })
    })?;
    let mut watcher = Command::new(std::env::current_exe()?)
        .arg("watch")
        .arg("--job")
        .arg(&journal.root)
        .current_dir(&service_root)
        .stdin(Stdio::null())
        .spawn()?;
    let result = capture_runner::run(&mut host(&journal)?, &journal, &mut record, &plan);
    drop(lock);
    let watchdog_status = watcher.wait()?;
    ensure!(watchdog_status.success(), "watchdog failed: {watchdog_status}");
    result?;
    println!("{}", serde_json::to_string_pretty(&record)?);
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Action::ExecOwned { spec } => capture_runner::command::exec_owned(&spec),
        Action::Watch { job } => {
            let journal = Journal::existing(job)?;
            capture_runner::watchdog::watch(&mut host(&journal)?, &journal)
        }
        Action::Recover { job } => {
            let journal = Journal::existing(job)?;
            capture_runner::cleanup::recover(&mut host(&journal)?, &journal)
        }
        Action::WatchHost { service_root } => loop {
            // No single job may stop supervision of the others.
            match job_roots(&service_root) {
                Ok(roots) => {
                    for root in roots {
                        if let Err(error) = watch_job(&root) {
                            eprintln!("watchdog {}: {error:#}", root.display());
                        }
                    }
                }
                Err(error) => eprintln!("watchdog {}: {error:#}", service_root.display()),
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        },
        Action::RunOnce(args) => run_once(*args),
    }
}
