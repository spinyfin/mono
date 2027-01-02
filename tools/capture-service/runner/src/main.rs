use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use capture_protocol::plan::{Capture, CapturePlan};
use capture_runner::admission::{self, NewJob, Slot, job_roots};
use capture_runner::driver::WindowHelper;
use capture_runner::job::{CAPTURE_MODES, TOOLS_FILE, Tools, native_host as host, run_published};
use capture_runner::ownership::{Bounds, Identity, Journal, Phase, durable_write, now_ms};
use clap::{Args, Parser, Subcommand};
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
    ExecOwned { spec: PathBuf, supervisor: i32 },
    /// Internal: supervise one job a controller publishes to this process.
    #[command(hide = true)]
    RunJob {
        #[arg(long)]
        job: PathBuf,
    },
    /// Print the capture modes this runner implements, as JSON.
    Capabilities {
        #[arg(long, requires = "capture_team_id")]
        capture_helper: Option<PathBuf>,
        #[arg(long, requires = "capture_helper")]
        capture_team_id: Option<String>,
    },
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
    /// Tighter bound on the build phase alone.
    #[arg(long)]
    build_deadline_seconds: Option<u64>,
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
        build_deadline_seconds,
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
    ensure!(
        build_deadline_seconds.is_none_or(|seconds| seconds > 0 && seconds <= 7200),
        "build deadline must be 1..7200 seconds"
    );
    let plan = CapturePlan::decode(&fs::read(plan)?)?;
    let window = window_helper(capture_helper.zip(capture_team_id), &plan)?;
    fs::create_dir_all(&service_root)?;
    let service_root = fs::canonicalize(service_root)?;
    let _admission = admission::try_claim(&service_root)?.context("host busy")?;
    ensure!(!admission::draining(&service_root)?, "host is draining");
    match admission::slot(&service_root)? {
        Slot::Free => {}
        Slot::Busy(root) => anyhow::bail!("host unavailable: incomplete job {}", root.display()),
        Slot::Quarantined(root) => anyhow::bail!("host unavailable: quarantined job {}", root.display()),
    }
    let pool = admission::service_pool(&service_root)?;
    // Resolve everything fallible before the job becomes visible.
    let tools = Tools {
        cube,
        bazel,
        jj,
        window,
    }
    .resolve()?;
    let table = SystemWorkspaceProcessTable;
    let supervisor = Identity::from(&table.snapshot(table.own_pid())?);
    let (journal, lock, mut record) = Journal::publish(&service_root, &job, |staging, root| {
        durable_write(&staging.join(TOOLS_FILE), &serde_json::to_vec(&tools)?)?;
        let new = NewJob {
            job: job.clone(),
            repo,
            revision,
            pool,
            supervisor,
            deadline_ms: now_ms() + deadline_seconds * 1000,
            bounds: Bounds {
                build_ms: build_deadline_seconds.map(|seconds| seconds * 1000),
                ..Bounds::default()
            },
        };
        Ok(admission::fresh_record(new, root))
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
        Action::ExecOwned { spec, supervisor } => capture_runner::command::exec_owned(&spec, supervisor),
        Action::RunJob { job } => {
            let table = SystemWorkspaceProcessTable;
            let me = Identity::from(&table.snapshot(table.own_pid())?);
            run_published(host, &job, &me, std::time::Duration::from_secs(30))
        }
        Action::Capabilities {
            capture_helper,
            capture_team_id,
        } => {
            let mut modes: Vec<&str> = CAPTURE_MODES.to_vec();
            if let Some((path, team_id)) = capture_helper.zip(capture_team_id) {
                let helper = WindowHelper {
                    path,
                    team_id,
                    codesign: "/usr/bin/codesign".into(),
                };
                if helper.path.is_file() && helper.requirement().is_ok() {
                    modes.push("window-capture/1");
                }
            }
            println!("{}", serde_json::to_string(&modes)?);
            Ok(())
        }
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
