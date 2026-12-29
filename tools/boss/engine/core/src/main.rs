use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use boss_engine::app::{self, default_socket_path, isolation::IsolationPaths};
use boss_engine::audit::{self, StartContext};
use boss_engine::build_info;
use boss_engine::cli::Cli;
use boss_engine_log_rotation::rotating_file::{RotatingFileWriter, RotatingState, open_append_file};
use boss_engine_log_rotation::trace_rotation::{self, RotatingJsonlWriter};

const TEXT_LOG_MAX_BYTES_ENV: &str = "BOSS_ENGINE_LOG_MAX_BYTES";
const TEXT_LOG_MAX_FILES_ENV: &str = "BOSS_ENGINE_LOG_MAX_FILES";
const STDERR_LOGGING_ENV: &str = "BOSS_ENGINE_STDERR_LOGGING";
/// Keep 20 100 MiB text-log backups plus the active segment: enough history
/// for incident forensics, with a finite 2.1 GiB upper bound.
const DEFAULT_TEXT_LOG_MAX_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_TEXT_LOG_MAX_FILES: usize = 20;

struct DualLogWriter {
    stderr: Option<io::Stderr>,
    file: Option<RotatingFileWriter>,
}

impl DualLogWriter {
    fn new(
        state: Option<Arc<Mutex<Option<RotatingState>>>>,
        path: PathBuf,
        max_bytes: u64,
        max_files: usize,
        log_to_stderr: bool,
    ) -> Self {
        Self {
            stderr: log_to_stderr.then(io::stderr),
            file: state.map(|state| RotatingFileWriter {
                path,
                state,
                max_bytes,
                max_files,
                log_name: "engine text log",
                rotate_after_write: false,
            }),
        }
    }
}

impl Write for DualLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(file) = &mut self.file {
            let _ = file.write_all(buf);
        }
        if let Some(stderr) = &mut self.stderr {
            stderr.write_all(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            let _ = file.flush();
        }
        if let Some(stderr) = &mut self.stderr {
            stderr.flush()?;
        }
        Ok(())
    }
}

/// Path for the structured-JSON engine trace file consumed by the Activity
/// Log viewer in the macOS app. Lives alongside other Boss state files.
///
/// A test fixture gets a stem-scoped filename in its own directory. Otherwise
/// it would take over the canonical `engine-trace.jsonl` name and push the
/// live engine's stream into a rotated file — the same "fixture writes into
/// production's state" family as the events-socket steal, just quieter.
fn engine_trace_jsonl_path(isolation: &IsolationPaths) -> Option<PathBuf> {
    // The trace log has no env override at all, so production's location is
    // the only thing this ever resolves to — and a fixture must be moved off it.
    let production = production_state_file(boss_log_files::ENGINE_TRACE_FILENAME);
    isolation.scope_if_production(
        production.clone(),
        production.as_deref(),
        boss_log_files::ENGINE_TRACE_FILENAME,
    )
}

/// Path for the engine lifecycle audit log. A fixture is moved off
/// production's file, but a deliberately-set `BOSS_ENGINE_AUDIT_PATH` still
/// wins — the same rule the events socket follows.
fn engine_audit_log_path(isolation: &IsolationPaths) -> Option<PathBuf> {
    let production = production_state_file(boss_log_files::ENGINE_AUDIT_FILENAME);
    isolation.scope_if_production(
        boss_log_files::default_audit_log_path(),
        production.as_deref(),
        boss_log_files::ENGINE_AUDIT_FILENAME,
    )
}

/// Where production would keep `filename` under its state root, ignoring any
/// env override. The isolation guard compares against this to tell a
/// deliberate override apart from an inherited production path.
fn production_state_file(filename: &str) -> Option<PathBuf> {
    Some(boss_log_files::default_state_root()?.join(filename))
}

fn resolve_log_path(isolation: &IsolationPaths) -> PathBuf {
    let production = boss_log_files::default_engine_text_log_path();
    let resolved = std::env::var("BOSS_ENGINE_LOG_PATH")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| production.clone())
        .unwrap_or_else(|| PathBuf::from(boss_log_files::ENGINE_TEXT_LOG_FILENAME));
    isolation
        .scope_if_production(
            Some(resolved.clone()),
            production.as_deref(),
            boss_log_files::ENGINE_TEXT_LOG_FILENAME,
        )
        .unwrap_or(resolved)
}

fn text_log_rotation_config() -> (u64, usize) {
    let max_bytes = boss_engine_utils::env_parse::env_parsed_or(TEXT_LOG_MAX_BYTES_ENV, DEFAULT_TEXT_LOG_MAX_BYTES);
    let max_files = boss_engine_utils::env_parse::env_parsed_or(TEXT_LOG_MAX_FILES_ENV, DEFAULT_TEXT_LOG_MAX_FILES);
    (max_bytes.max(1), max_files)
}

fn open_log_file(path: &Path, max_files: usize) -> Result<RotatingState> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create engine log directory {}", parent.display()))?;
    }
    // A restart normally continues appending to the active segment, so prune
    // here as well as on rotation. Otherwise a restart storm could retain
    // arbitrarily many segments without ever writing enough to rotate again.
    boss_engine_log_rotation::rotating_file::prune_old_rotated(path, max_files, "engine text log");
    open_append_file(path)
        .map(RotatingState::new)
        .with_context(|| format!("failed to open engine log file {}", path.display()))
}

/// Build the runtime by hand rather than via `#[tokio::main]`: its implicit
/// drop waits for every blocking task forever, so a wedged subprocess could
/// keep the process alive after the engine had finished shutting down. See
/// [`boss_engine::runtime_shutdown`].
fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build the tokio runtime")?;
    let result = runtime.block_on(run_engine());
    boss_engine::runtime_shutdown::shutdown_engine_runtime(runtime);
    result
}

async fn run_engine() -> Result<()> {
    // Hand the Bazel-stamped build identity to engine_lib before anything
    // reads it. The stamped `boss_build_provenance` crate is linked only
    // here, in the leaf binary — never into engine_lib — so a new commit
    // sha relinks this binary without recompiling the library or
    // re-executing its tests (see `build_info`'s module docs,
    // `stamped_provenance_isolation_test`, and the `bazel-forbidden-deps`
    // rules `stamped-leaves-not-in-libraries-or-tests` and
    // `engine-binary-links-stamped-leaves`).
    install_stamped_provenance();

    // Handle --version before the full startup so we print
    // "boss-engine <version>" (tag-derived `1.0.N` on a stamped
    // release, `0.0.0-dev` unstamped) and exit without initialising
    // logging or touching the audit log. The version comes from the
    // `boss_build_info` leaf crate, same as `boss` / `bossctl`.
    if boss_build_info::print_version_if_requested(&boss_build_info::version_string("boss-engine")) {
        return Ok(());
    }

    // Parse the CLI before logging is wired up: the socket path decides
    // whether this process is a test fixture, and a fixture's trace / audit /
    // text logs must not land on the production engine's files. Clap prints
    // its own usage errors to stderr, so nothing is lost by parsing first.
    let cli = Cli::parse();
    let socket_path = cli
        .socket_path
        .as_deref()
        .map(PathBuf::from)
        .or_else(default_socket_path)
        .context("HOME must be set to derive the default frontend socket path")?;
    let isolation = IsolationPaths::derive(&socket_path.to_string_lossy());

    let log_path = resolve_log_path(&isolation);
    let (text_max_bytes, text_max_files) = text_log_rotation_config();
    let file_writer = match open_log_file(&log_path, text_max_files) {
        Ok(file) => Some(Arc::new(Mutex::new(Some(file)))),
        Err(err) => {
            eprintln!(
                "boss-engine: could not enable file logging at {}: {err}",
                log_path.display()
            );
            None
        }
    };

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Text layer: compact human-readable output to stderr + a bounded rolling
    // log. This is retained for incident forensics, but is not an unbounded
    // durable surface: 20 100 MiB backups plus the active segment are kept.
    let text_log_path = log_path.clone();
    let log_to_stderr = std::env::var(STDERR_LOGGING_ENV).as_deref() != Ok("0");
    let text_layer = tracing_subscriber::fmt::layer()
        .compact()
        .with_target(false)
        .with_writer(move || {
            DualLogWriter::new(
                file_writer.clone(),
                text_log_path.clone(),
                text_max_bytes,
                text_max_files,
                log_to_stderr,
            )
        });

    // JSON layer: structured JSONL for the macOS Activity Log viewer.
    // Best-effort — silently skipped if the file cannot be opened.
    // Rotation is purely size-based: startup only rotates the existing
    // trace file if it's already at or over the threshold (so a restart
    // storm can't evict retained history on its own), and the same
    // threshold rotation fires mid-run when it's crossed.
    let (trace_max_bytes, trace_max_files) = trace_rotation::trace_rotation_config();
    let (json_trace_path, json_state_arc) = match engine_trace_jsonl_path(&isolation) {
        None => (PathBuf::new(), Arc::new(Mutex::new(None))),
        Some(path) => {
            trace_rotation::rotate_on_startup(&path, trace_max_bytes, trace_max_files);
            let state = match trace_rotation::open_trace_file(&path) {
                Ok(file) => Some(RotatingState::new(file)),
                Err(err) => {
                    eprintln!(
                        "boss-engine: could not open engine-trace JSONL at {}: {err}",
                        path.display()
                    );
                    None
                }
            };
            (path, Arc::new(Mutex::new(state)))
        }
    };
    let json_layer = tracing_subscriber::fmt::layer().json().with_writer(move || {
        RotatingJsonlWriter::new(RotatingFileWriter {
            path: json_trace_path.clone(),
            state: json_state_arc.clone(),
            max_bytes: trace_max_bytes,
            max_files: trace_max_files,
            log_name: "trace file",
            rotate_after_write: true,
        })
    });

    tracing_subscriber::registry()
        .with(env_filter)
        .with(text_layer)
        .with(json_layer)
        .init();

    tracing::info!(log_path = %log_path.display(), "boss-engine logging initialized");

    refresh_stale_host_repobin_from_bundle(&isolation);

    if let Some(audit_path) = engine_audit_log_path(&isolation) {
        audit::set_audit_path(audit_path);
    }

    audit::record_start(build_start_context(&isolation));

    install_audit_panic_hook();

    let result = app::run(cli).await;

    let reason = match &result {
        Ok(()) => "normal".to_owned(),
        Err(err) => format!("error:{}", short_error(err)),
    };
    audit::record_shutdown(reason);

    result
}

/// When running as the production bundled engine (`BOSS_BIN_DIR` set and not a
/// test fixture), refresh a stale regular-file host `repobin` (e.g.
/// `~/bin/repobin` beside `~/bin/repobin.yaml`) from the bundled binary so
/// non-Boss shells also pick up repobin fixes after a Boss update.
fn refresh_stale_host_repobin_from_bundle(isolation: &IsolationPaths) {
    if isolation.is_test_fixture {
        return;
    }
    let Some(boss_bin_dir) = std::env::var_os("BOSS_BIN_DIR").filter(|v| !v.is_empty()) else {
        return;
    };
    let bundled_repobin = PathBuf::from(boss_bin_dir).join("repobin");
    if !bundled_repobin.is_file() {
        return;
    }
    let path_var = std::env::var_os("PATH");
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    match boss_engine_worker_bin::environment::refresh_stale_host_repobin(
        &bundled_repobin,
        path_var.as_deref(),
        home_dir.as_deref(),
    ) {
        Ok(Some(refreshed)) => {
            tracing::info!(
                peer = %refreshed.display(),
                bundled = %bundled_repobin.display(),
                "refreshed stale host repobin binary from Boss bundle"
            );
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                ?err,
                bundled = %bundled_repobin.display(),
                "failed to refresh stale host repobin binary from Boss bundle; continuing"
            );
        }
    }
}

/// Copy the constants Bazel stamped into `boss_build_provenance` into
/// engine_lib's process-wide provenance cell. Runs first in `run_engine`,
/// so the "already installed" branch is unreachable in practice; it is
/// kept non-fatal because a duplicate install is a wiring bug worth a
/// line on stderr, not a reason to refuse to start the engine.
fn install_stamped_provenance() {
    let stamped = build_info::Provenance {
        version: boss_build_provenance::version(),
        git_sha: boss_build_provenance::git_sha(),
        git_dirty: boss_build_provenance::git_dirty(),
        build_time: boss_build_provenance::build_time(),
    };
    if let Err(already_installed) = build_info::install_provenance(stamped) {
        // Logging is not wired up yet at this point, so stderr is the
        // only surface available.
        eprintln!("boss-engine: build provenance was already installed ({already_installed:?}); keeping it");
    }
}

fn build_start_context(isolation: &IsolationPaths) -> StartContext {
    let argv: Vec<String> = std::env::args().collect();
    let parent_command = parent_command_line();
    let engine_version = Some(build_info::version().to_owned());
    // Prefer the isolation-derived db path so a fixture's audit `start` row
    // names the db it actually opened, not production's — otherwise this
    // record is actively misleading in exactly the forensic scenario the
    // isolation guard exists for (working out which engine touched which
    // file after the fact).
    let state_db_path = isolation.derived.db.clone().or_else(|| {
        std::env::var_os("BOSS_DB_PATH")
            .map(PathBuf::from)
            .or_else(boss_log_files::default_state_db_path)
    });
    let prior_state_db_size = state_db_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());
    let socket_paths = collect_known_socket_paths(isolation);
    StartContext {
        argv,
        engine_version,
        socket_paths,
        state_db_path,
        prior_state_db_size,
        parent_command,
        launched_by: Some(audit::launched_by_label().to_owned()),
        app_pid: audit::app_pid_from_env(),
        exe_path: std::env::current_exe().ok(),
    }
}

/// Best-effort lookup of the parent process command line. Uses `ps`
/// because nothing else in the engine pulls in a procfs / sysctl
/// dependency and `ps` is reliably available on macOS.
fn parent_command_line() -> Option<String> {
    let ppid = unsafe { libc::getppid() };
    if ppid <= 0 {
        return None;
    }
    let output = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &ppid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if line.is_empty() { None } else { Some(line) }
}

fn collect_known_socket_paths(isolation: &IsolationPaths) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    // Frontend socket: BOSS_SOCKET_PATH overrides the default; the
    // engine itself reads `cli.socket_path`, but the env mirrors the
    // CLI's default and is what the macOS app sets.
    if let Some(p) = std::env::var_os("BOSS_SOCKET_PATH") {
        paths.push(PathBuf::from(p));
    } else {
        if let Some(path) = default_socket_path() {
            paths.push(path);
        }
    }

    // Prefer the isolation-derived events socket so a fixture's audit record
    // names the socket it actually bound, not production's (this resolver
    // re-reads $BOSS_EVENTS_SOCKET, which a fixture pane inherits pointed at
    // production). Falls back to that env/production resolution only for a
    // production start, where it's correct by definition.
    let events_socket = isolation
        .derived
        .events_socket
        .clone()
        .unwrap_or_else(boss_engine::runner::engine_events_socket_path);
    // `engine_events_socket_path` returns `PathBuf::default()` (empty) when
    // HOME is unset and no override is set; pushing that would record an
    // empty path in the audit log instead of nothing at all.
    if !events_socket.as_os_str().is_empty() {
        paths.push(events_socket);
    }

    paths
}

/// Wrap the existing panic hook so a crash record always lands in the
/// audit log before the process unwinds. We do this in `main` rather
/// than inside `app::serve`'s panic hook so even a panic during init
/// (config load, log dir creation, etc.) leaves a trail.
fn install_audit_panic_hook() {
    let prior = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(|s| s.as_str()))
            .unwrap_or("panic");
        let reason = format!("crash:{}", short_message(payload));
        audit::record_shutdown(reason);
        prior(info);
    }));
}

fn short_error(err: &anyhow::Error) -> String {
    short_message(&format!("{err}"))
}

fn short_message(msg: &str) -> String {
    let trimmed: String = msg.lines().next().unwrap_or("").chars().take(200).collect();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed
    }
}
