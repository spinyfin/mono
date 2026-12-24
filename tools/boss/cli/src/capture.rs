//! `boss capture`: capture app images on a remote Mac through the engine.
//!
//! The command pins the source to one commit (plus a working-copy snapshot when
//! asked), submits a plan, follows the job and saves verified results in the
//! workspace. It talks only to the engine's capture requests; see
//! `tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md`.
//!
//! Exit codes: 0 verified results and cleanup, 2 invalid options or plan,
//! 3 source unavailable or mismatched, 4 build failed, 5 capture failed,
//! 6 remote unavailable (nothing ran locally), 7 authorization or
//! configuration, 8 cleanup, transfer or acceptance uncertain, 130 cancelled.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use boss_protocol::{
    CaptureArtifact, CaptureJobState, CaptureJobView, CaptureRefusal, CaptureRefusalCode, CaptureSourceKind,
    FrontendEvent, FrontendRequest, MAX_CAPTURE_CHUNK_BYTES,
};
use capture_protocol::MAX_PLAN_BYTES;
use capture_protocol::plan::{Argument, CapturePlan};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use tokio::signal::unix::{Signal, SignalKind, signal};
use uuid::Uuid;

use crate::data::{WorkerClient, connect_for_work};
use crate::propose::parse_wait_duration_secs;
use crate::{CliError, OutputMode, RunContext};
use boss_cli_capture::download::{self as capture_download, Partial, Published, ResultChunkClient};
use boss_cli_capture::local::{self as capture_local, LocalJob, Runner};
use boss_cli_capture::source::{Overlay, Resolved, SourceRequest, Workspace};
use boss_cli_capture::{
    EXIT_BUILD, EXIT_CANCELLED, EXIT_CAPTURE, EXIT_CONFIG, EXIT_INCOMPLETE, EXIT_INVALID, EXIT_SOURCE, EXIT_UNAVAILABLE,
};

const BOSS_PROFILE: &str = include_str!(env!("BOSS_CAPTURE_PROFILE"));

const MAX_WAIT_SECS: u64 = 30 * 60;
const MAX_BUILD_SECS: u64 = 2 * 60 * 60;
const MAX_CAPTURE_SECS: u64 = 10 * 60;
const WATCH_MS: u64 = 30_000;
const HEARTBEAT: Duration = Duration::from_secs(30);
/// How long past a wait deadline an engine reply is still accepted.
const REPLY_GRACE: Duration = Duration::from_secs(5);
/// The least time a finished job's results get to download.
const MIN_DOWNLOAD: Duration = Duration::from_secs(10);
/// How long Ctrl-C waits for the service to confirm cancellation and cleanup.
const CANCEL_ACK: Duration = Duration::from_secs(15);
const MAX_WATCH_FAILURES: u32 = 3;
const SERVICE_LOG: &str = "capture.log";

pub(crate) fn fail(code: u8, message: impl Into<String>) -> CliError {
    CliError::Exit {
        code,
        message: message.into(),
    }
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct CaptureArgs {
    #[command(subcommand)]
    command: Option<CaptureCommand>,
    #[command(flatten)]
    submit: SubmitArgs,
}

#[derive(Debug, Subcommand)]
enum CaptureCommand {
    /// Print the current state of a capture request.
    Status { request_id: String },
    /// Reconnect to a capture request, wait for it and download its results.
    Wait {
        request_id: String,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long, value_parser = parse_wait_duration_secs)]
        wait_timeout: Option<u64>,
    },
    /// Ask for a capture request to be cancelled and cleaned up.
    Cancel { request_id: String },
}

#[derive(Debug, Args)]
struct SubmitArgs {
    /// GitHub `owner/repo`; defaults to the workspace's GitHub remote.
    #[arg(long)]
    repo: Option<String>,
    /// Capture the pushed head of this branch.
    #[arg(long, conflicts_with = "commit")]
    branch: Option<String>,
    /// Capture this commit.
    #[arg(long)]
    commit: Option<String>,
    /// `remote` builds a pushed commit; `workspace` adds the working copy's
    /// uncommitted changes without pushing them.
    #[arg(long, value_enum, default_value_t = Source::Remote)]
    source: Source,
    /// Built-in capture recipe (the default when `--plan` is not given).
    #[arg(long, value_enum, conflicts_with = "plan")]
    profile: Option<Profile>,
    /// Capture plan file, in place of a profile.
    #[arg(long)]
    plan: Option<PathBuf>,
    /// Capture only this state of the plan; repeatable.
    #[arg(long)]
    state: Vec<String>,
    /// App appearance for the profile.
    #[arg(long, value_enum, conflicts_with = "plan")]
    appearance: Option<Appearance>,
    /// Window size for the profile, as WIDTHxHEIGHT.
    #[arg(long, value_parser = parse_size, conflicts_with = "plan")]
    size: Option<String>,
    /// Extra app argument for the profile; repeatable.
    #[arg(long, allow_hyphen_values = true, conflicts_with = "plan")]
    arg: Vec<String>,
    /// Where results go, inside the workspace. Default:
    /// `.boss-captures/<request-id>/`.
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// Build deadline, such as `45m`; at most 2h.
    #[arg(long, value_parser = parse_wait_duration_secs)]
    build_timeout: Option<u64>,
    /// Deadline for each state's capture; at most 10m.
    #[arg(long, value_parser = parse_wait_duration_secs)]
    capture_timeout: Option<u64>,
    /// How long to wait for a host and the result; at most 30m.
    #[arg(long, value_parser = parse_wait_duration_secs)]
    wait_timeout: Option<u64>,
    /// Run the installed local runner instead, after the remote service was
    /// unavailable for the same request. Local windows may appear.
    #[arg(long, requires = "after_unavailable")]
    local: bool,
    /// The request id that reported the remote service unavailable.
    #[arg(long, requires = "local")]
    after_unavailable: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum Source {
    Remote,
    Workspace,
}

impl Source {
    fn kind(self) -> CaptureSourceKind {
        match self {
            Self::Remote => CaptureSourceKind::Remote,
            Self::Workspace => CaptureSourceKind::Workspace,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Profile {
    Boss,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Appearance {
    Light,
    Dark,
}

fn parse_size(raw: &str) -> Result<String, String> {
    let lower = raw.to_ascii_lowercase();
    let valid = lower.split_once('x').is_some_and(|(width, height)| {
        [width, height]
            .iter()
            .all(|side| side.parse::<f64>().is_ok_and(|side| side.is_finite() && side > 1.0))
    });
    if valid {
        Ok(lower)
    } else {
        Err("expected WIDTHxHEIGHT, such as 1600x900".to_owned())
    }
}

pub(crate) async fn run_capture_command(args: CaptureArgs, ctx: &RunContext) -> Result<(), CliError> {
    let run_id = std::env::var("BOSS_RUN_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            fail(
                EXIT_CONFIG,
                "BOSS_RUN_ID is not set — `boss capture` only works inside a Boss worker session.",
            )
        })?;
    match args.command {
        Some(CaptureCommand::Status { request_id }) => status(ctx, &run_id, &request_id).await,
        Some(CaptureCommand::Wait {
            request_id,
            out_dir,
            wait_timeout,
        }) => wait(ctx, &run_id, &request_id, out_dir.as_deref(), wait_timeout).await,
        Some(CaptureCommand::Cancel { request_id }) => cancel(ctx, &run_id, &request_id).await,
        None => submit(args.submit, ctx, &run_id).await,
    }
}

fn request_id(raw: &str) -> Result<String, CliError> {
    Uuid::parse_str(raw)
        .map(|id| id.to_string())
        .map_err(|_| fail(EXIT_INVALID, format!("`{raw}` is not a capture request id")))
}

fn current_dir() -> Result<PathBuf, CliError> {
    std::env::current_dir().map_err(CliError::internal)
}

async fn connect(ctx: &RunContext) -> Result<WorkerClient, CliError> {
    connect_for_work(ctx)
        .await
        .map_err(|error| fail(EXIT_CONFIG, format!("cannot reach the Boss engine: {error}")))
}

fn interrupts() -> Result<Signal, CliError> {
    signal(SignalKind::interrupt()).map_err(CliError::internal)
}

/// The plan to submit, and the same plan narrowed to the selected states.
#[derive(Debug)]
struct Plan {
    full_json: String,
    effective_json: Vec<u8>,
    states: Vec<String>,
    outputs: Vec<String>,
}

fn build_plan(args: &SubmitArgs, cwd: &Path) -> Result<Plan, CliError> {
    let invalid = |message: String| fail(EXIT_INVALID, message);
    let bytes = match &args.plan {
        Some(path) => {
            let path = cwd.join(path);
            let size = std::fs::metadata(&path)
                .map_err(|error| invalid(format!("cannot read plan {}: {error}", path.display())))?
                .len();
            if size > MAX_PLAN_BYTES as u64 {
                return Err(invalid(format!("plan {} is larger than the limit", path.display())));
            }
            std::fs::read(&path).map_err(|error| invalid(format!("cannot read plan {}: {error}", path.display())))?
        }
        None => BOSS_PROFILE.as_bytes().to_vec(),
    };
    let mut plan = CapturePlan::decode(&bytes).map_err(|error| invalid(format!("invalid capture plan: {error}")))?;

    let known: Vec<&str> = plan.states.iter().map(|state| state.name.as_str()).collect();
    let mut seen = BTreeSet::new();
    for name in &args.state {
        if !seen.insert(name) {
            return Err(invalid(format!("--state {name} was given twice")));
        }
        if !known.contains(&name.as_str()) {
            let hint = if args.plan.is_none() {
                format!(". To ask the app for a UI state, use --arg=--capture-reveal-state={name}")
            } else {
                String::new()
            };
            return Err(invalid(format!(
                "unknown state `{name}`; the plan has: {}{hint}",
                known.join(", ")
            )));
        }
    }

    let extra = args
        .appearance
        .map(|appearance| match appearance {
            Appearance::Light => "--capture-appearance=light".to_owned(),
            Appearance::Dark => "--capture-appearance=dark".to_owned(),
        })
        .into_iter()
        .chain(args.size.as_ref().map(|size| format!("--capture-size={size}")))
        .chain(args.arg.iter().cloned());
    for value in extra {
        for state in &mut plan.states {
            state.app.argv.push(Argument::Literal { value: value.clone() });
        }
    }
    let encode = |plan: &CapturePlan| {
        plan.validate()
            .map_err(|error| invalid(format!("invalid capture plan: {error}")))?;
        serde_json::to_string(plan).map_err(CliError::internal)
    };
    let full_json = encode(&plan)?;
    plan.select_states(&args.state)
        .map_err(|error| invalid(error.to_string()))?;
    Ok(Plan {
        effective_json: encode(&plan)?.into_bytes(),
        states: plan.states.iter().map(|state| state.name.clone()).collect(),
        outputs: plan.states.iter().map(|state| state.output_png.clone()).collect(),
        full_json,
    })
}

/// Phase lines on stderr: one per change, plus a bounded heartbeat.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Progress {
    quiet: bool,
    #[builder(default = Instant::now())]
    started: Instant,
    request_id: String,
    #[builder(default)]
    current: String,
    #[builder(default = Instant::now())]
    printed: Instant,
    /// The last phase that ran the source, for classifying a failure.
    forward: Option<&'static str>,
    #[builder(default)]
    phases: Vec<Value>,
}

impl Progress {
    fn new(quiet: bool, request_id: &str) -> Self {
        Self::builder().quiet(quiet).request_id(request_id).build()
    }

    fn note(&self, message: &str) {
        if !self.quiet {
            eprintln!("{message}");
        }
    }

    fn phase(&mut self, name: &str) {
        let changed = self.current != name;
        if !changed && self.printed.elapsed() < HEARTBEAT {
            return;
        }
        if changed {
            self.current = name.to_owned();
            self.phases
                .push(json!({"phase": name, "after_ms": self.started.elapsed().as_millis() as u64}));
        }
        self.printed = Instant::now();
        self.note(&format!(
            "[{}s] {name} (request {})",
            self.started.elapsed().as_secs(),
            self.request_id
        ));
    }

    fn job(&mut self, job: &CaptureJobView, states: &[String]) {
        let label = match job.state {
            CaptureJobState::Accepted => "waiting for host".to_owned(),
            CaptureJobState::Capturing if !states.is_empty() => format!("capturing {}", states.join(", ")),
            state => state_name(state),
        };
        self.forward = match job.state {
            CaptureJobState::Preparing => Some("preparing"),
            CaptureJobState::Building => Some("building"),
            CaptureJobState::Capturing => Some("capturing"),
            _ => self.forward,
        };
        self.phase(&label);
    }
}

fn state_name(state: CaptureJobState) -> String {
    json!(state).as_str().unwrap_or("unknown").to_owned()
}

fn is_terminal(state: CaptureJobState) -> bool {
    use CaptureJobState as S;
    match state {
        S::Accepted | S::Preparing | S::Building | S::Capturing | S::Cleaning | S::Recovering => false,
        S::Succeeded
        | S::Failed
        | S::Cancelled
        | S::Quarantined
        | S::RemoteUnavailable
        | S::Disabled
        | S::NotConfigured
        | S::OutcomeUnknown => true,
    }
}

fn unavailable_note(request_id: &str, fallback_eligible: bool) -> String {
    if fallback_eligible {
        format!(
            "No local app was launched. A local fallback is available: repeat the same options with \
             `--local --after-unavailable {request_id}` (local windows may appear)."
        )
    } else {
        "No local app was launched. This request is not eligible for a local fallback.".to_owned()
    }
}

fn refused(refusal: CaptureRefusal, request_id: &str) -> CliError {
    use CaptureRefusalCode as Code;
    let message = refusal.message;
    match refusal.code {
        Code::Busy | Code::Disabled | Code::RemoteUnavailable | Code::NotEligible => fail(
            EXIT_UNAVAILABLE,
            format!("{message}\n{}", unavailable_note(request_id, refusal.fallback_eligible)),
        ),
        Code::Incompatible | Code::NotConfigured | Code::Unauthorized => fail(EXIT_CONFIG, message),
        Code::Confinement => fail(EXIT_SOURCE, message),
        Code::Invalid => fail(EXIT_INVALID, message),
        Code::OutcomeUnknown => fail(
            EXIT_INCOMPLETE,
            format!("{message}\nCheck `boss capture status {request_id}` before retrying."),
        ),
    }
}

fn unexpected(event: FrontendEvent) -> CliError {
    fail(EXIT_INCOMPLETE, format!("unexpected engine response: {event:?}"))
}

/// Await `reply` no later than `until`; `None` once that has passed.
async fn by<T>(until: Instant, reply: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout(until.saturating_duration_since(Instant::now()), reply)
        .await
        .ok()
}

/// The wait deadline passed with the job unfinished.
fn stopped_waiting(state: CaptureJobState, id: &str, custom_out_dir: Option<&Path>) -> CliError {
    let wait_cmd = capture_download::wait_command(id, custom_out_dir);
    let message = format!(
        "stopped waiting while the job was {}. It was not cancelled: `{wait_cmd}` or `boss capture cancel {id}`",
        state_name(state)
    );
    if state == CaptureJobState::Accepted {
        fail(
            EXIT_UNAVAILABLE,
            format!(
                "{message}\nNo local app was launched, and this request is not eligible for a local fallback \
                 while the job remains accepted."
            ),
        )
    } else {
        fail(EXIT_INCOMPLETE, message)
    }
}

/// The engine never answered a submission.
fn unanswered_submission(id: &str, custom_out_dir: Option<&Path>) -> CliError {
    let wait_cmd = capture_download::wait_command(id, custom_out_dir);
    fail(
        EXIT_INCOMPLETE,
        format!(
            "the engine did not answer within the wait timeout, so it cannot tell whether the request was \
             accepted. Nothing was resubmitted or cancelled: check `boss capture status {id}`, then \
             `{wait_cmd}` or `boss capture cancel {id}`"
        ),
    )
}

/// One request about an existing job.
async fn job_request(
    client: &mut WorkerClient,
    request: FrontendRequest,
    request_id: &str,
) -> Result<CaptureJobView, CliError> {
    let response = client.send_request(&request).await.map_err(|error| {
        fail(
            EXIT_INCOMPLETE,
            format!("lost contact with the engine: {error:#}. Retry `boss capture status {request_id}`"),
        )
    })?;
    match response {
        FrontendEvent::CaptureJob { job } => Ok(job),
        FrontendEvent::CaptureRefused { refusal } if refusal.code == CaptureRefusalCode::Invalid => {
            Err(fail(EXIT_INCOMPLETE, refusal.message))
        }
        FrontendEvent::CaptureRefused { refusal } => Err(refused(refusal, request_id)),
        other => Err(unexpected(other)),
    }
}

async fn status(ctx: &RunContext, run_id: &str, raw: &str) -> Result<(), CliError> {
    let id = request_id(raw)?;
    let mut client = connect(ctx).await?;
    let request = FrontendRequest::CaptureStatus {
        run_id: run_id.to_owned(),
        request_id: id.clone(),
    };
    let job = job_request(&mut client, request, &id).await?;
    print_job(ctx, &job)
}

async fn cancel(ctx: &RunContext, run_id: &str, raw: &str) -> Result<(), CliError> {
    let id = request_id(raw)?;
    let mut client = connect(ctx).await?;
    let request = FrontendRequest::CancelCapture {
        run_id: run_id.to_owned(),
        request_id: id.clone(),
    };
    let job = job_request(&mut client, request, &id).await?;
    print_job(ctx, &job)
}

fn print_job(ctx: &RunContext, job: &CaptureJobView) -> Result<(), CliError> {
    if matches!(ctx.output_mode, OutputMode::Json) {
        println!("{}", serde_json::to_string_pretty(job).map_err(CliError::internal)?);
        return Ok(());
    }
    println!("request {}: {}", job.request_id, state_name(job.state));
    if let Some(phase) = &job.phase {
        println!("phase: {phase}");
    }
    println!(
        "cleanup: {}",
        if job.cleanup_verified {
            "verified"
        } else {
            "not verified"
        }
    );
    for (label, failure) in [
        ("failure", &job.original_failure),
        ("cleanup failure", &job.cleanup_failure),
    ] {
        if let Some(failure) = failure {
            println!("{label}: {failure}");
        }
    }
    for artifact in &job.artifacts {
        println!("artifact: {} ({} bytes)", artifact.name, artifact.size);
    }
    Ok(())
}

/// Cancel after Ctrl-C and describe how far cleanup got, within [`CANCEL_ACK`].
/// Uses its own connection: the one in use may be waiting for a reply.
async fn cancel_after_interrupt(ctx: &RunContext, run_id: &str, request_id: &str) -> CliError {
    let pending = format!("cancellation requested; cleanup pending: `boss capture status {request_id}`");
    let outcome = tokio::time::timeout(CANCEL_ACK, async {
        let mut client = connect(ctx).await?;
        let cancel = FrontendRequest::CancelCapture {
            run_id: run_id.to_owned(),
            request_id: request_id.to_owned(),
        };
        let mut job = job_request(&mut client, cancel, request_id).await?;
        while !job.cleanup_verified && !is_terminal(job.state) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let status = FrontendRequest::CaptureStatus {
                run_id: run_id.to_owned(),
                request_id: request_id.to_owned(),
            };
            job = job_request(&mut client, status, request_id).await?;
        }
        Ok::<_, CliError>(job)
    })
    .await;
    let message = match outcome {
        Ok(Ok(job)) if job.cleanup_verified => "cancelled; cleanup complete".to_owned(),
        Ok(Ok(_)) | Err(_) => pending,
        Ok(Err(error)) => {
            format!("cancellation could not be confirmed: {error}. Check `boss capture status {request_id}`")
        }
    };
    fail(EXIT_CANCELLED, message)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Adapter exposing `WorkerClient` through `boss_cli_capture::download::ResultChunkClient`.
struct WorkerChunkClient<'a>(&'a mut WorkerClient);

impl ResultChunkClient for WorkerChunkClient<'_> {
    async fn send_request(&mut self, request: &FrontendRequest) -> anyhow::Result<FrontendEvent> {
        self.0.send_request(request).await
    }
}

/// The output directory and the manifest kept in it.
struct Session {
    dir: PathBuf,
    manifest: Value,
    custom_out_dir: Option<PathBuf>,
    /// When true, leave an existing manifest written for a different request
    /// (such as a local fallback sharing the unavailable request's directory)
    /// untouched on disk.
    preserve_existing: bool,
}

impl Session {
    #[cfg(test)]
    fn open(
        workspace: &Path,
        dir: PathBuf,
        request_ids: &[&str],
        request_id: &str,
        requested: Value,
        resolved: Value,
    ) -> Result<Self, CliError> {
        Self::open_with_options(
            workspace,
            dir,
            request_ids,
            request_id,
            requested,
            resolved,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_options(
        workspace: &Path,
        dir: PathBuf,
        request_ids: &[&str],
        request_id: &str,
        requested: Value,
        resolved: Value,
        custom_out_dir: Option<PathBuf>,
        preserve_other_request: bool,
    ) -> Result<Self, CliError> {
        capture_download::prepare(workspace, &dir, request_ids)?;
        let earlier = capture_download::read_manifest(&dir);
        let preserve_existing = preserve_other_request
            && earlier
                .as_ref()
                .and_then(|value| value["request_id"].as_str())
                .is_some_and(|existing| existing != request_id);
        let mut manifest = json!({
            "request_id": request_id,
            "cli_version": env!("CARGO_PKG_VERSION"),
            "requested": requested,
            "resolved": resolved,
            "state": "submitting",
            "cleanup_verified": false,
            "failure": {},
            "artifacts": [],
            "timings": {"submitted_unix_ms": unix_ms()},
        });
        if !preserve_existing
            && let Some(version) = earlier
                .as_ref()
                .filter(|value| value["request_id"].as_str() == Some(request_id))
                .and_then(|value| value.get("runner_version"))
        {
            manifest["runner_version"] = version.clone();
        }
        if !preserve_existing {
            capture_download::write_manifest(&dir, &manifest)?;
        }
        Ok(Self {
            dir,
            manifest,
            custom_out_dir,
            preserve_existing,
        })
    }

    fn observe(&mut self, job: &CaptureJobView) {
        self.manifest["state"] = json!(job.state);
        self.manifest["cleanup_verified"] = json!(job.cleanup_verified);
        self.manifest["failure"]["phase"] = json!(job.phase);
        self.manifest["failure"]["original"] = json!(job.original_failure);
        self.manifest["failure"]["cleanup"] = json!(job.cleanup_failure);
    }

    /// Record how the command ended, then report it.
    fn close(mut self, ctx: &RunContext, progress: &Progress, result: Result<(), CliError>) -> Result<(), CliError> {
        if let Err(error) = &result {
            self.manifest["failure"]["message"] = json!(error.to_string());
        }
        self.manifest["timings"]["finished_unix_ms"] = json!(unix_ms());
        self.manifest["timings"]["elapsed_ms"] = json!(progress.started.elapsed().as_millis() as u64);
        self.manifest["timings"]["phases"] = json!(progress.phases);
        if !self.preserve_existing {
            capture_download::write_manifest(&self.dir, &self.manifest)?;
        }
        if matches!(ctx.output_mode, OutputMode::Json) {
            println!(
                "{}",
                serde_json::to_string_pretty(&self.manifest).map_err(CliError::internal)?
            );
        } else {
            for path in self.manifest["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|artifact| artifact["path"].as_str())
            {
                println!("{path}");
            }
            println!("{}", self.dir.join(capture_download::MANIFEST).display());
        }
        result
    }
}

/// Where a finished job's files are read from.
enum Files<'a> {
    Engine {
        client: &'a mut WorkerClient,
        run_id: &'a str,
    },
    /// The local runner's copied results and its job directory.
    Local { files: &'a Path, job_root: &'a Path },
}

impl Files<'_> {
    async fn fetch(
        &mut self,
        request_id: &str,
        artifact: &CaptureArtifact,
        dir: &Path,
        save_as: &str,
        custom_out_dir: Option<&Path>,
    ) -> Result<Published, CliError> {
        match self {
            Self::Engine { client, run_id } => {
                let mut adapter = WorkerChunkClient(client);
                Ok(
                    capture_download::fetch(&mut adapter, run_id, request_id, artifact, dir, save_as, custom_out_dir)
                        .await?,
                )
            }
            Self::Local { files, .. } => {
                let bytes = std::fs::read(files.join(&artifact.name)).map_err(CliError::internal)?;
                let mut partial = Partial::begin(dir, save_as)?;
                partial.write(&bytes)?;
                Ok(partial.publish(artifact)?)
            }
        }
    }
}

/// Save a finished job's complete artifacts and truncated logs and decide how the command ends.
/// `outputs` is `Some(list)` when the plan's declared PNG names are known, or
/// `None` when recovering via `wait` without the original manifest.
async fn finish(
    session: &mut Session,
    mut files: Files<'_>,
    job: &CaptureJobView,
    phase: Option<&str>,
    outputs: Option<&[String]>,
) -> Result<(), CliError> {
    session.observe(job);
    let mut saved = Vec::new();
    let mut records = Vec::new();
    let mut transfer_error = None;
    let phase = job.phase.as_deref().or(phase);
    let request_id = &job.request_id;
    let custom_out_dir = session.custom_out_dir.as_deref().map(Path::to_path_buf);
    // Where to look next: the engine tracks only the jobs it submitted.
    let (local, recheck) = match &files {
        Files::Engine { .. } => (false, format!("Check `boss capture status {request_id}`")),
        Files::Local { job_root, .. } => (
            true,
            format!(
                "The engine does not track local runs; see the runner's job record {} and {}",
                job_root.join("ownership.json").display(),
                session.dir.join(capture_local::RUNNER_LOG).display()
            ),
        ),
    };
    let finished = matches!(job.state, CaptureJobState::Succeeded | CaptureJobState::Failed);
    // A cancelled local run keeps its runner log, the only record of it here.
    if finished || (local && job.state == CaptureJobState::Cancelled) {
        for artifact in &job.artifacts {
            let save_as = if artifact.name == SERVICE_LOG && phase == Some("building") {
                "build.log"
            } else {
                &artifact.name
            };
            // A truncated log is still evidence; a partial image is not.
            if !artifact.complete && artifact.media_type.as_deref() != Some("text/plain") {
                records.push(json!({"name": save_as, "complete": false}));
                continue;
            }
            match files
                .fetch(
                    &job.request_id,
                    artifact,
                    &session.dir,
                    save_as,
                    custom_out_dir.as_deref(),
                )
                .await
            {
                Ok(published) => {
                    records.push(json!({
                        "name": save_as,
                        "path": published.path,
                        "sha256": published.sha256,
                        "size": published.size,
                        "width": published.dimensions.map(|(width, _)| width),
                        "height": published.dimensions.map(|(_, height)| height),
                        "complete": artifact.complete,
                    }));
                    saved.push((save_as.to_owned(), published.path));
                }
                Err(error) => {
                    records.push(json!({"name": save_as, "complete": false, "error": error.to_string()}));
                    transfer_error.get_or_insert(error);
                }
            }
        }
    }
    session.manifest["artifacts"] = json!(records);

    let detail = job.original_failure.as_deref().unwrap_or("no detail was reported");
    let logs: Vec<_> = saved
        .iter()
        .filter(|(name, _)| name.ends_with(".log"))
        .map(|(_, path)| path.display().to_string())
        .collect();
    let see_logs = if logs.is_empty() {
        String::new()
    } else {
        format!(". See {}", logs.join(", "))
    };
    let unclean = || {
        fail(
            EXIT_INCOMPLETE,
            format!(
                "cleanup is not verified: {}. {recheck}",
                job.cleanup_failure.as_deref().unwrap_or("no confirmation was received")
            ),
        )
    };
    match job.state {
        CaptureJobState::Succeeded => {
            if let Some(error) = transfer_error {
                return Err(error);
            }
            match outputs {
                Some(outputs) => {
                    let have = |name: &str| saved.iter().any(|(saved, _)| saved == name);
                    let mut missing: Vec<&str> =
                        outputs.iter().map(String::as_str).filter(|name| !have(name)).collect();
                    if outputs.is_empty() && !saved.iter().any(|(name, _)| name.ends_with(".png")) {
                        missing.push("any PNG");
                    }
                    if !missing.is_empty() {
                        return Err(fail(
                            EXIT_CAPTURE,
                            format!("the job reported success without {}{see_logs}", missing.join(", ")),
                        ));
                    }
                }
                None => {
                    return Err(fail(
                        EXIT_INCOMPLETE,
                        format!(
                            "the job succeeded, but the expected output images could not be verified because \
                             {} has no request manifest. If the capture used `--out-dir`, re-run \
                             `boss capture wait {request_id} --out-dir <original-dir>`{see_logs}",
                            session.dir.display()
                        ),
                    ));
                }
            }
            if !job.cleanup_verified {
                return Err(unclean());
            }
            Ok(())
        }
        CaptureJobState::Failed if !job.cleanup_verified => Err(unclean()),
        CaptureJobState::Failed => {
            let (code, what) = match phase {
                Some("preparing") => (EXIT_SOURCE, "preparing the source"),
                Some("building") => (EXIT_BUILD, "the build"),
                _ => (EXIT_CAPTURE, "the capture"),
            };
            Err(fail(code, format!("{what} failed: {detail}{see_logs}")))
        }
        CaptureJobState::Cancelled => Err(fail(
            EXIT_CANCELLED,
            if job.cleanup_verified {
                "the capture was cancelled; cleanup complete".to_owned()
            } else {
                format!("the capture was cancelled; cleanup pending. {recheck}")
            },
        )),
        CaptureJobState::RemoteUnavailable | CaptureJobState::Disabled => Err(fail(
            EXIT_UNAVAILABLE,
            format!(
                "the remote capture service is {}\n{}",
                if job.state == CaptureJobState::Disabled {
                    "disabled"
                } else {
                    "unavailable"
                },
                unavailable_note(request_id, job.fallback_eligible)
            ),
        )),
        CaptureJobState::NotConfigured => Err(fail(EXIT_CONFIG, "remote capture is not configured on this engine")),
        CaptureJobState::Accepted
        | CaptureJobState::Preparing
        | CaptureJobState::Building
        | CaptureJobState::Capturing
        | CaptureJobState::Cleaning
        | CaptureJobState::Recovering
        | CaptureJobState::Quarantined
        | CaptureJobState::OutcomeUnknown => Err(fail(
            EXIT_INCOMPLETE,
            format!(
                "the job ended as {}: {detail}. {recheck} before retrying",
                state_name(job.state)
            ),
        )),
    }
}

/// What following one accepted job needs.
struct Follow<'a> {
    ctx: &'a RunContext,
    run_id: &'a str,
    client: WorkerClient,
    interrupted: Signal,
    deadline: Instant,
}

impl Follow<'_> {
    /// Watch until the job is terminal, then download its results.
    async fn complete(
        mut self,
        session: &mut Session,
        progress: &mut Progress,
        mut job: CaptureJobView,
        states: &[String],
        outputs: Option<&[String]>,
    ) -> Result<(), CliError> {
        let id = job.request_id.clone();
        let wait_cmd = capture_download::wait_command(&id, session.custom_out_dir.as_deref());
        let mut failures = 0;
        loop {
            progress.job(&job, states);
            session.observe(&job);
            if is_terminal(job.state) {
                break;
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(stopped_waiting(job.state, &id, session.custom_out_dir.as_deref()));
            }
            let request = FrontendRequest::CaptureWatch {
                run_id: self.run_id.to_owned(),
                request_id: id.clone(),
                cursor: job.cursor,
                timeout_ms: (remaining.as_millis() as u64).clamp(1, WATCH_MS),
            };
            let client = &mut self.client;
            let step = async {
                let asked = Instant::now();
                let next = job_request(client, request, &id).await;
                // An engine that answers at once must not be polled in a loop.
                let unchanged = next.as_ref().map_or(true, |next| next.cursor == job.cursor);
                if unchanged && asked.elapsed() < Duration::from_secs(1) {
                    tokio::time::sleep(Duration::from_secs(1).min(remaining)).await;
                }
                next
            };
            let next = tokio::select! {
                next = by(self.deadline + REPLY_GRACE, step) => {
                    next.ok_or_else(|| stopped_waiting(job.state, &id, session.custom_out_dir.as_deref()))?
                }
                _ = self.interrupted.recv() => {
                    return Err(cancel_after_interrupt(self.ctx, self.run_id, &id).await);
                }
            };
            match next {
                Ok(next) => {
                    failures = 0;
                    job = next;
                }
                Err(error @ CliError::Exit { code: EXIT_CONFIG, .. }) => return Err(error),
                Err(error) => {
                    failures += 1;
                    if failures >= MAX_WATCH_FAILURES {
                        return Err(fail(
                            EXIT_INCOMPLETE,
                            format!("lost track of the job: {error}. Retry `{wait_cmd}`"),
                        ));
                    }
                }
            }
        }
        progress.phase("downloading");
        let phase = progress.forward;
        let files = Files::Engine {
            client: &mut self.client,
            run_id: self.run_id,
        };
        // A job that finished right at the deadline still gets time to download.
        let until = self.deadline.max(Instant::now() + MIN_DOWNLOAD);
        tokio::select! {
            result = by(until, finish(session, files, &job, phase, outputs)) => result.unwrap_or_else(|| {
                Err(fail(
                    EXIT_INCOMPLETE,
                    format!("the capture finished but its results did not arrive in time; run `{wait_cmd}`"),
                ))
            }),
            _ = self.interrupted.recv() => Err(fail(
                EXIT_CANCELLED,
                format!("download interrupted after the capture finished; run `{wait_cmd}`"),
            )),
        }
    }
}

async fn wait(
    ctx: &RunContext,
    run_id: &str,
    raw: &str,
    out_dir: Option<&Path>,
    wait_timeout: Option<u64>,
) -> Result<(), CliError> {
    let id = request_id(raw)?;
    let cwd = current_dir()?;
    let workspace = Workspace::discover(&cwd)?;
    let ids = [id.as_str()];
    let dir = capture_download::output_dir(&workspace.root, &cwd, out_dir, &id, &ids)?;
    let deadline = Instant::now() + Duration::from_secs(wait_timeout.unwrap_or(MAX_WAIT_SECS).min(MAX_WAIT_SECS));
    let wait_cmd = capture_download::wait_command(&id, out_dir);
    let (client, job) = by(deadline + REPLY_GRACE, async {
        let mut client = connect(ctx).await?;
        let request = FrontendRequest::CaptureStatus {
            run_id: run_id.to_owned(),
            request_id: id.clone(),
        };
        let job = job_request(&mut client, request, &id).await?;
        Ok::<_, CliError>((client, job))
    })
    .await
    .ok_or_else(|| {
        fail(
            EXIT_INCOMPLETE,
            format!(
                "the engine did not answer within the wait timeout. The job was not cancelled: \
                 `{wait_cmd}` or `boss capture cancel {id}`"
            ),
        )
    })??;
    // Keep what the submitting command recorded about the request.
    let earlier = capture_download::read_manifest(&dir);
    let earlier_for_id = earlier
        .as_ref()
        .filter(|value| value["request_id"].as_str() == Some(id.as_str()));
    let requested = earlier_for_id
        .map(|value| value["requested"].clone())
        .unwrap_or(Value::Null);
    let resolved = earlier_for_id
        .map(|value| value["resolved"].clone())
        .unwrap_or(Value::Null);
    let strings = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    };
    let states = strings(&requested["states"]);
    let outputs = requested.get("outputs").and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    });
    let mut session = Session::open_with_options(
        &workspace.root,
        dir,
        &ids,
        &id,
        requested,
        resolved,
        out_dir.map(Path::to_path_buf),
        true,
    )?;
    let mut progress = Progress::new(ctx.quiet, &id);
    let follow = Follow {
        ctx,
        run_id,
        client,
        interrupted: interrupts()?,
        deadline,
    };
    let result = follow
        .complete(&mut session, &mut progress, job, &states, outputs.as_deref())
        .await;
    session.close(ctx, &progress, result)
}

/// Effective deadlines in seconds, after applying the service limits.
#[derive(Clone, Copy)]
struct Timeouts {
    wait: u64,
    build: u64,
    capture: u64,
}

async fn upload(
    client: &mut WorkerClient,
    run_id: &str,
    request_id: &str,
    overlay: &Overlay,
) -> Result<String, CliError> {
    let upload_id = Uuid::new_v4().to_string();
    let mut offset = 0;
    loop {
        let end = overlay.bytes.len().min(offset + MAX_CAPTURE_CHUNK_BYTES);
        let eof = end == overlay.bytes.len();
        let request = FrontendRequest::CaptureUploadSourceChunk {
            run_id: run_id.to_owned(),
            request_id: request_id.to_owned(),
            upload_id: upload_id.clone(),
            offset: offset as u64,
            data_base64: STANDARD.encode(&overlay.bytes[offset..end]),
            manifest_json: (offset == 0).then(|| overlay.manifest_json.clone()),
            eof,
        };
        let response = client.send_request(&request).await.map_err(|error| {
            fail(
                EXIT_INCOMPLETE,
                format!("uploading the working-copy snapshot failed: {error:#}. Nothing was submitted"),
            )
        })?;
        match response {
            FrontendEvent::CaptureSourceChunkAccepted { .. } => {}
            FrontendEvent::CaptureRefused { refusal } => return Err(refused(refusal, request_id)),
            other => return Err(unexpected(other)),
        }
        if eof {
            return Ok(upload_id);
        }
        offset = end;
    }
}

/// Everything decided before the engine is contacted.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Submission {
    workspace: Workspace,
    resolved: Resolved,
    source: CaptureSourceKind,
    plan: Plan,
    request_id: String,
    after_unavailable: Option<String>,
    dir: PathBuf,
    custom_out_dir: Option<PathBuf>,
    timeouts: Timeouts,
    requested: Value,
}

impl Submission {
    fn prepare(args: &SubmitArgs, run_id: &str, quiet: bool) -> Result<Self, CliError> {
        if args.local && args.source == Source::Workspace {
            return Err(fail(
                EXIT_INVALID,
                "--local cannot capture working-copy changes; the local runner builds pushed commits only",
            ));
        }
        let after_unavailable = args.after_unavailable.as_deref().map(request_id).transpose()?;
        let cwd = current_dir()?;
        let plan = build_plan(args, &cwd)?;
        let request_id = Uuid::new_v4().to_string();
        if !quiet {
            eprintln!("resolving source (request {request_id})");
        }
        let workspace = Workspace::discover(&cwd)?;
        let resolved = workspace.resolve(&SourceRequest {
            repo: args.repo.as_deref(),
            branch: args.branch.as_deref(),
            commit: args.commit.as_deref(),
            source: args.source.kind(),
            run_id,
        })?;
        if !quiet {
            let overlay = resolved
                .overlay
                .as_ref()
                .map_or("none", |overlay| overlay.digest.as_str());
            eprintln!("source: base {} overlay {overlay}", resolved.commit_sha);
        }
        let source = if resolved.overlay.is_some() {
            CaptureSourceKind::Workspace
        } else {
            CaptureSourceKind::Remote
        };
        if args.source == Source::Workspace && resolved.overlay.is_none() && !quiet {
            eprintln!(
                "the working copy has no changes against {}; capturing that commit",
                resolved.commit_sha
            );
        }
        let timeouts = Timeouts {
            wait: args.wait_timeout.unwrap_or(MAX_WAIT_SECS).min(MAX_WAIT_SECS),
            build: args.build_timeout.unwrap_or(MAX_BUILD_SECS).min(MAX_BUILD_SECS),
            capture: args.capture_timeout.unwrap_or(MAX_CAPTURE_SECS).min(MAX_CAPTURE_SECS),
        };
        if !quiet {
            eprintln!(
                "timeouts: wait {}s, build {}s, capture {}s per state",
                timeouts.wait, timeouts.build, timeouts.capture
            );
        }
        // A fallback is the same request as the unavailable one, including
        // where its results go.
        let default_name = after_unavailable.as_deref().unwrap_or(&request_id);
        let mut ids = vec![request_id.as_str()];
        ids.extend(after_unavailable.as_deref());
        let dir = capture_download::output_dir(&workspace.root, &cwd, args.out_dir.as_deref(), default_name, &ids)?;
        let requested = json!({
            "repo": args.repo,
            "branch": args.branch,
            "commit": args.commit,
            "source": args.source.kind(),
            "plan": args.plan,
            "profile": args.plan.is_none().then_some("boss"),
            "states": plan.states,
            "outputs": plan.outputs,
            "appearance": args.appearance.map(|appearance| format!("{appearance:?}").to_ascii_lowercase()),
            "size": args.size,
            "args": args.arg,
            "timeouts_seconds": {"wait": timeouts.wait, "build": timeouts.build, "capture": timeouts.capture},
            "after_unavailable": after_unavailable,
        });
        Ok(Self::builder()
            .workspace(workspace)
            .resolved(resolved)
            .source(source)
            .plan(plan)
            .request_id(request_id)
            .maybe_after_unavailable(after_unavailable)
            .dir(dir)
            .maybe_custom_out_dir(args.out_dir.clone())
            .timeouts(timeouts)
            .requested(requested)
            .build())
    }

    fn request(&self, run_id: &str, upload_id: Option<String>) -> FrontendRequest {
        FrontendRequest::CaptureSubmit {
            run_id: run_id.to_owned(),
            request_id: self.request_id.clone(),
            repository: self.resolved.repository.clone(),
            commit_sha: self.resolved.commit_sha.clone(),
            source: self.source,
            plan_json: self.plan.full_json.clone(),
            selected_states: self.plan.states.clone(),
            required_render_profile: None,
            wait_timeout_ms: self.timeouts.wait * 1000,
            build_timeout_ms: Some(self.timeouts.build * 1000),
            capture_timeout_ms: Some(self.timeouts.capture * 1000),
            output_dir: self.dir.to_string_lossy().into_owned(),
            local_after_unavailable: self.after_unavailable.clone(),
            tree_digest: self.resolved.overlay.as_ref().map(|overlay| overlay.digest.clone()),
            upload_id,
        }
    }

    fn open_session(&self) -> Result<Session, CliError> {
        let mut ids = vec![self.request_id.as_str()];
        ids.extend(self.after_unavailable.as_deref());
        let resolved = json!({
            "repository": self.resolved.repository,
            "commit_sha": self.resolved.commit_sha,
            "source": self.source,
            "tree_digest": self.resolved.overlay.as_ref().map(|overlay| &overlay.digest),
        });
        Session::open_with_options(
            &self.workspace.root,
            self.dir.clone(),
            &ids,
            &self.request_id,
            self.requested.clone(),
            resolved,
            self.custom_out_dir.clone(),
            false,
        )
    }
}

async fn submit(args: SubmitArgs, ctx: &RunContext, run_id: &str) -> Result<(), CliError> {
    let submission = Submission::prepare(&args, run_id, ctx.quiet)?;
    if submission.after_unavailable.is_some() {
        return local_fallback(ctx, run_id, submission).await;
    }
    let id = submission.request_id.clone();
    let mut session = submission.open_session()?;
    let mut progress = Progress::new(ctx.quiet, &id);
    let result = remote(ctx, run_id, &submission, &mut session, &mut progress).await;
    session.close(ctx, &progress, result)
}

async fn remote(
    ctx: &RunContext,
    run_id: &str,
    submission: &Submission,
    session: &mut Session,
    progress: &mut Progress,
) -> Result<(), CliError> {
    let id = &submission.request_id;
    let wait = Duration::from_secs(submission.timeouts.wait);
    let unsent = || {
        fail(
            EXIT_INCOMPLETE,
            "the engine did not answer within the wait timeout. Nothing was submitted",
        )
    };
    let setup = Instant::now() + wait;
    let mut client = by(setup, connect(ctx)).await.ok_or_else(unsent)??;
    let mut interrupted = interrupts()?;
    let upload_id = match &submission.resolved.overlay {
        Some(overlay) => {
            progress.phase("uploading");
            let uploaded = tokio::select! {
                uploaded = by(setup, upload(&mut client, run_id, id, overlay)) => {
                    uploaded.unwrap_or_else(|| Err(unsent()))
                }
                _ = interrupted.recv() => Err(fail(EXIT_CANCELLED, "cancelled; nothing was submitted")),
            };
            Some(uploaded?)
        }
        None => None,
    };

    progress.phase("waiting for host");
    let deadline = Instant::now() + wait;
    let request = submission.request(run_id, upload_id);
    let response = {
        let pending = client.send_request(&request);
        tokio::pin!(pending);
        let expired = tokio::time::sleep((deadline + REPLY_GRACE).saturating_duration_since(Instant::now()));
        tokio::pin!(expired);
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        loop {
            tokio::select! {
                response = &mut pending => break response,
                _ = &mut expired => return Err(unanswered_submission(id, session.custom_out_dir.as_deref())),
                _ = heartbeat.tick() => progress.phase("waiting for host"),
                _ = interrupted.recv() => {
                    // Until the engine has recorded the request there is
                    // nothing to cancel, so keep the submission moving.
                    let answered = tokio::time::timeout(Duration::from_secs(2), &mut pending).await;
                    if let Ok(Ok(FrontendEvent::CaptureRefused { .. })) = answered {
                        return Err(fail(EXIT_CANCELLED, "cancelled; the request was not accepted"));
                    }
                    return Err(cancel_after_interrupt(ctx, run_id, id).await);
                }
            }
        }
    };
    let response = response.map_err(|error| {
        fail(
            EXIT_INCOMPLETE,
            format!(
                "cannot tell whether the request was accepted: {error:#}. Check `boss capture status {id}` \
                 before retrying"
            ),
        )
    })?;
    let job = match response {
        FrontendEvent::CaptureJob { job } => job,
        FrontendEvent::CaptureRefused { refusal } => {
            // The engine records an unavailable fleet against the request.
            session.manifest["state"] = if refusal.code == CaptureRefusalCode::RemoteUnavailable {
                json!(CaptureJobState::RemoteUnavailable)
            } else {
                json!("not_accepted")
            };
            if refusal.code == CaptureRefusalCode::Invalid {
                // The engine answers `invalid` both before and after it has
                // recorded a request; only an unknown id proves the former.
                let status = FrontendRequest::CaptureStatus {
                    run_id: run_id.to_owned(),
                    request_id: id.clone(),
                };
                let answer = by(deadline + REPLY_GRACE, client.send_request(&status))
                    .await
                    .ok_or_else(|| unanswered_submission(id, session.custom_out_dir.as_deref()))?;
                let known = !matches!(
                    answer,
                    Ok(FrontendEvent::CaptureRefused { refusal }) if refusal.code == CaptureRefusalCode::Unauthorized
                );
                if known {
                    return Err(fail(
                        EXIT_INCOMPLETE,
                        format!("{}. Check `boss capture status {id}` before retrying", refusal.message),
                    ));
                }
            }
            return Err(refused(refusal, id));
        }
        other => return Err(unexpected(other)),
    };
    let follow = Follow {
        ctx,
        run_id,
        client,
        interrupted,
        deadline,
    };
    follow
        .complete(
            session,
            progress,
            job,
            &submission.plan.states,
            Some(&submission.plan.outputs),
        )
        .await
}

/// The plan with no state allowed longer than the capture timeout, which is
/// how the local runner enforces it.
fn clamp_state_timeouts(plan_json: &[u8], capture_secs: u64) -> Result<Vec<u8>, CliError> {
    let mut plan = CapturePlan::decode(plan_json).map_err(CliError::internal)?;
    for state in &mut plan.states {
        state.timeout_ms = state.timeout_ms.min(capture_secs.saturating_mul(1000));
    }
    serde_json::to_vec(&plan).map_err(CliError::internal)
}

async fn local_fallback(ctx: &RunContext, run_id: &str, submission: Submission) -> Result<(), CliError> {
    let id = submission.request_id.clone();
    let until = Instant::now() + Duration::from_secs(submission.timeouts.wait) + REPLY_GRACE;
    let response = by(until, async {
        let mut client = connect(ctx).await?;
        Ok::<_, CliError>(client.send_request(&submission.request(run_id, None)).await)
    })
    .await
    .ok_or_else(|| unanswered_submission(&id, submission.custom_out_dir.as_deref()))??
    .map_err(|error| {
        fail(
            EXIT_CONFIG,
            format!("the engine must authorize a local capture: {error:#}"),
        )
    })?;
    let authorization = match response {
        FrontendEvent::CaptureLocalFallbackAuthorized { authorization } => authorization,
        FrontendEvent::CaptureRefused { refusal } => return Err(refused(refusal, &id)),
        other => return Err(unexpected(other)),
    };
    eprintln!("WARNING: {}", authorization.warning);
    let descriptor = std::env::var_os("BOSS_CAPTURE_LOCAL_RUNNER")
        .map_or_else(|| PathBuf::from(capture_local::DESCRIPTOR), PathBuf::from);
    // The installation must belong to root.
    let runner = Runner::installed(&descriptor, 0, &submission.resolved.repository).map_err(|why| {
        fail(
            EXIT_CONFIG,
            format!(
                "{}\nNo usable runner is installed: {why}. No local app was launched.",
                authorization.runner_requirement
            ),
        )
    })?;
    let mut interrupted = interrupts()?;
    let previous = submission
        .after_unavailable
        .as_deref()
        .and_then(|after| capture_download::previous_attempt(&submission.dir, after));
    let plan_json = clamp_state_timeouts(&submission.plan.effective_json, submission.timeouts.capture)?;
    let mut session = submission.open_session()?;
    session.manifest["runner_version"] = json!(runner.version());
    let mut progress = Progress::new(ctx.quiet, &id);
    progress.phase("running the local capture runner");
    let states = submission.plan.states.len() as u64;
    let job = LocalJob::builder()
        .request_id(&id)
        .revision(&submission.resolved.commit_sha)
        .plan_json(&plan_json)
        .outputs(&submission.plan.outputs)
        .deadline(capture_local::job_deadline(
            submission.timeouts.build,
            submission.timeouts.capture,
            states,
        ))
        .build_deadline(Duration::from_secs(submission.timeouts.build))
        .build();
    let result = match runner.run(&job, &mut interrupted).await {
        Ok(run) => {
            let mut names = submission.plan.outputs.clone();
            names.push(capture_local::RUNNER_LOG.to_owned());
            let aside = previous.map_or(Ok(()), |previous| {
                capture_download::set_aside(&session.dir, &previous, &names)
            });
            match aside {
                Ok(()) => {
                    let files = Files::Local {
                        files: run.files.path(),
                        job_root: &run.job_root,
                    };
                    finish(&mut session, files, &run.job, None, Some(&submission.plan.outputs)).await
                }
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    };
    session.close(ctx, &progress, result)
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    #[derive(Debug, clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: CaptureArgs,
    }

    fn parse(args: &[&str]) -> Result<CaptureArgs, clap::Error> {
        Harness::try_parse_from([&["capture"], args].concat()).map(|harness| harness.args)
    }

    #[test]
    fn incompatible_fleet_reports_configuration_error() {
        let refusal = CaptureRefusal::builder()
            .code(CaptureRefusalCode::Incompatible)
            .fallback_eligible(false)
            .message("capture fleet is incompatible with this request")
            .build();
        let error = refused(refusal, "request");
        assert!(matches!(error, CliError::Exit { code: EXIT_CONFIG, .. }));
        assert!(
            error
                .to_string()
                .contains("capture fleet is incompatible with this request")
        );
    }

    #[test]
    fn conflicting_and_malformed_options_are_rejected() {
        for bad in [
            &["--branch", "b", "--commit", "abcd"][..],
            &["--plan", "p.json", "--profile", "boss"],
            &["--plan", "p.json", "--appearance", "dark"],
            &["--plan", "p.json", "--arg=--x"],
            &["--size", "wide"],
            &["--size", "1x900"],
            &["--appearance", "sepia"],
            &["--source", "local"],
            &["--build-timeout", "0"],
            &["--local"],
            &["--after-unavailable", "x"],
            &["--repo", "a/b", "status", "id"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&["--size", "1600x900", "--arg", "--x", "--appearance", "dark"]).is_ok());
        assert!(parse(&["wait", "id", "--out-dir", "d"]).is_ok());
    }

    #[test]
    fn profile_options_become_app_arguments_of_the_boss_plan() {
        let args = parse(&["--appearance", "dark", "--size", "1600X900", "--arg", "--x"]).unwrap();
        let plan = build_plan(&args.submit, Path::new("/")).unwrap();
        let decoded = CapturePlan::decode(plan.full_json.as_bytes()).unwrap();
        let argv: Vec<_> = decoded.states[0]
            .app
            .argv
            .iter()
            .filter_map(|argument| match argument {
                Argument::Literal { value } => Some(value.as_str()),
                _ => None,
            })
            .collect();
        assert!(argv.ends_with(&["--capture-appearance=dark", "--capture-size=1600x900", "--x"]));
        assert_eq!(plan.states, ["default"]);
        assert_eq!(plan.outputs, ["default.png"]);
    }

    #[test]
    fn local_runs_clamp_each_state_to_the_capture_timeout() {
        let args = parse(&[]).unwrap();
        let plan = build_plan(&args.submit, Path::new("/")).unwrap();
        let clamped = clamp_state_timeouts(&plan.effective_json, 1).unwrap();
        let decoded = CapturePlan::decode(&clamped).unwrap();
        assert!(decoded.states.iter().all(|state| state.timeout_ms == 1000));
    }

    #[tokio::test]
    async fn an_unclean_local_run_points_to_the_runner_record_not_the_engine() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(temp.path()).unwrap();
        let dir = workspace.join("out");
        let mut session = Session::open(&workspace, dir, &["job"], "job", Value::Null, Value::Null).unwrap();
        for state in [CaptureJobState::Succeeded, CaptureJobState::Cancelled] {
            let job = CaptureJobView::builder()
                .cleanup_verified(false)
                .cursor(0_u64)
                .fallback_eligible(false)
                .request_id("job")
                .state(state)
                .build();
            let files = Files::Local {
                files: &workspace,
                job_root: Path::new("/service/jobs/job"),
            };
            let error = finish(&mut session, files, &job, None, Some(&[])).await;
            // Success without any PNG is reported before the cleanup state.
            let message = match error {
                Err(error) => error.to_string(),
                Ok(()) => panic!("an unverified cleanup cannot succeed"),
            };
            assert!(!message.contains("boss capture status"), "{message}");
            if state == CaptureJobState::Cancelled {
                assert!(message.contains("/service/jobs/job/ownership.json"), "{message}");
                assert!(message.contains("runner.log"), "{message}");
            }
        }
    }

    #[test]
    fn unknown_and_repeated_states_are_refused_before_submission() {
        for states in [&["--state", "board"][..], &["--state", "default", "--state", "default"]] {
            let args = parse(states).unwrap();
            let error = build_plan(&args.submit, Path::new("/")).unwrap_err();
            assert!(matches!(error, CliError::Exit { code: EXIT_INVALID, .. }), "{error}");
        }
    }

    #[test]
    fn wait_session_preserves_an_earlier_manifest_for_a_different_request() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(temp.path()).unwrap();
        let dir = workspace.join("out");
        let unavailable = "11111111-1111-4111-8111-111111111111";
        let fallback = "22222222-2222-4222-8222-222222222222";
        capture_download::prepare(&workspace, &dir, &[fallback, unavailable]).unwrap();
        let original = json!({
            "request_id": fallback,
            "runner_version": "1.2.3",
            "requested": {"after_unavailable": unavailable},
            "artifacts": [{"name": "default.png", "complete": true}],
        });
        capture_download::write_manifest(&dir, &original).unwrap();

        let session = Session::open_with_options(
            &workspace,
            dir.clone(),
            &[unavailable],
            unavailable,
            Value::Null,
            Value::Null,
            None,
            true,
        )
        .unwrap();
        assert!(session.preserve_existing);
        assert_eq!(capture_download::read_manifest(&dir).unwrap(), original);
    }

    #[tokio::test]
    async fn wait_without_known_outputs_refuses_to_exit_zero() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(temp.path()).unwrap();
        let dir = workspace.join("out");
        let mut session = Session::open(&workspace, dir, &["job"], "job", Value::Null, Value::Null).unwrap();
        let job = CaptureJobView::builder()
            .cleanup_verified(true)
            .cursor(0_u64)
            .fallback_eligible(false)
            .request_id("job")
            .state(CaptureJobState::Succeeded)
            .build();
        let files = Files::Local {
            files: &workspace,
            job_root: Path::new("/service/jobs/job"),
        };
        let error = finish(&mut session, files, &job, None, None).await.unwrap_err();
        assert!(
            matches!(
                error,
                CliError::Exit {
                    code: EXIT_INCOMPLETE,
                    ..
                }
            ),
            "{error}"
        );
        assert!(error.to_string().contains("--out-dir"), "{error}");
    }

    #[test]
    fn stopped_waiting_hint_includes_custom_out_dir() {
        let error = stopped_waiting(CaptureJobState::Building, "req-1", Some(Path::new("shots/out")));
        assert!(
            error
                .to_string()
                .contains("boss capture wait req-1 --out-dir shots/out"),
            "{error}"
        );
    }
}
