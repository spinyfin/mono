//! Jobs over the runner's real journal, cleanup and watchdog, with the machine
//! effects faked and the supervisor a thread that a test can pause or kill.
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use capture_protocol::plan::CapturePlan;
use capture_protocol::request::request_hash;
use capture_protocol::v1::job_reference::Key;
use capture_protocol::v1::{Deadlines, Job, JobReference, JobState, PinnedSource, SubmitJobRequest};
use capture_runner::job::{CAPTURE_MODES, Tools, run_published};
use capture_runner::ownership::{Identity, Journal, Lease, Record, identity_of, now_ms};
use capture_service::jobs::{Config, Executor, Jobs, Limits};

const WAIT: Duration = Duration::from_secs(30);
pub const CLIENT: &str = "urn:capture:client:engine-a";

/// What the faked machine does, and where it stops to let a test look.
#[derive(Default)]
struct State {
    pause_at: Option<&'static str>,
    paused: bool,
    crash: bool,
    dead: bool,
    fail_at: Option<&'static str>,
    crash_publication: bool,
    png: Option<Vec<u8>>,
    log: Vec<u8>,
    launches: u32,
}

#[derive(Default)]
pub struct Script {
    state: Mutex<State>,
    changed: Condvar,
}

impl Script {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait(&self, what: &str, ready: impl Fn(&State) -> bool) {
        let (state, timeout) = self
            .changed
            .wait_timeout_while(self.lock(), WAIT, |state| !ready(state))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        drop(state);
        assert!(!timeout.timed_out(), "timed out waiting for {what}");
    }

    /// Block the supervisor the first time it reaches `step`.
    pub fn pause_at(&self, step: &'static str) {
        self.lock().pause_at = Some(step);
    }

    pub fn wait_paused(&self) {
        self.wait("the supervisor to pause", |state| state.paused);
    }

    pub fn release(&self) {
        self.lock().paused = false;
        self.changed.notify_all();
    }

    /// Kill the paused supervisor, leaving its journal as it stands.
    pub fn crash(&self) {
        {
            let mut state = self.lock();
            state.crash = true;
            state.paused = false;
        }
        self.changed.notify_all();
        self.wait("the supervisor to die", |state| state.dead);
    }

    pub fn fail_at(&self, step: &'static str) {
        self.lock().fail_at = Some(step);
    }

    /// Die between acceptance and publication.
    pub fn crash_publication(&self) {
        self.lock().crash_publication = true;
    }

    /// The bytes each captured image will hold; empty writes none.
    pub fn image(&self, bytes: Vec<u8>) {
        self.lock().png = Some(bytes);
    }

    pub fn log(&self, bytes: Vec<u8>) {
        self.lock().log = bytes;
    }

    pub fn launches(&self) -> u32 {
        self.lock().launches
    }

    fn at(&self, step: &'static str) -> Result<()> {
        let mut state = self.lock();
        if state.pause_at == Some(step) {
            state.pause_at = None;
            state.paused = true;
            self.changed.notify_all();
            while state.paused {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if std::mem::take(&mut state.crash) {
                drop(state);
                panic!("simulated supervisor crash at {step}");
            }
        }
        if state.fail_at == Some(step) {
            bail!("simulated failure at {step}");
        }
        Ok(())
    }
}

/// A PNG header of the given total size.
pub fn png(size: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x04\0\0\0\x03".to_vec();
    bytes.extend((bytes.len()..size).map(|i| (i % 251) as u8));
    bytes
}

struct Machine(Arc<Script>);

impl capture_runner::Host for Machine {
    fn leases(&mut self, _: &Journal, _: &mut Record) -> Result<Vec<Lease>> {
        Ok(Vec::new())
    }
    fn acquire(&mut self, _: &Journal, record: &mut Record) -> Result<Lease> {
        Ok(Lease {
            id: "lease".into(),
            workspace: record.pool.join("workspaces/one"),
        })
    }
    fn position(&mut self, _: &Journal, _: &mut Record) -> Result<()> {
        self.0.at("position")
    }
    fn build(&mut self, journal: &Journal, _: &mut Record, _: &CapturePlan) -> Result<()> {
        let control = journal.root.join("control");
        fs::create_dir_all(&control)?;
        fs::write(control.join("1.stdout"), &self.0.lock().log)?;
        self.0.at("build")
    }
    fn capture(&mut self, _: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()> {
        let image = self.0.lock().png.clone().unwrap_or_else(|| png(64));
        fs::create_dir_all(&record.output)?;
        for state in plan.states.iter().filter(|_| !image.is_empty()) {
            fs::write(record.output.join(&state.output_png), &image)?;
        }
        self.0.at("capture")
    }
    fn stop(&mut self, _: &Journal, _: &mut Record) -> Result<()> {
        self.0.at("stop")
    }
    fn unregister(&mut self, _: &Journal, _: &mut Record, _: &Path) -> Result<()> {
        Ok(())
    }
    fn remove_runtime(&mut self, _: &Record) -> Result<()> {
        Ok(())
    }
    fn release(&mut self, _: &Journal, _: &mut Record, _: &Lease) -> Result<()> {
        Ok(())
    }
    fn verify(&mut self, _: &Journal, _: &mut Record) -> Result<()> {
        self.0.at("verify")
    }
}

struct Threads {
    script: Arc<Script>,
    modes: Vec<String>,
}

impl Executor for Threads {
    fn supervise(&self, root: &Path) -> Result<Identity> {
        self.script.at("supervise")?;
        {
            let mut state = self.script.lock();
            assert!(!std::mem::take(&mut state.crash_publication), "simulated service crash");
            state.launches += 1;
        }
        let me = identity_of(std::process::id().try_into()?)?;
        let (script, root, identity) = (self.script.clone(), root.to_owned(), me.clone());
        thread::spawn(move || {
            let run = catch_unwind(AssertUnwindSafe(|| {
                run_published(|_| Ok(Machine(script.clone())), &root, &identity, WAIT)
            }));
            if run.is_err() {
                // The thread is gone, but this process is not: record that the
                // supervisor is.
                let journal = Journal::existing(&root).unwrap();
                let mut record = journal.load().unwrap();
                record.supervisor = Identity {
                    pid: i32::MAX - 1,
                    start_micros: 1,
                };
                journal.save(&record).unwrap();
                script.lock().dead = true;
                script.changed.notify_all();
            }
        });
        Ok(me)
    }

    fn watch(&self, root: &Path) -> Result<()> {
        let journal = Journal::existing(root)?;
        capture_runner::watchdog::tick(&mut Machine(self.script.clone()), &journal, 30_000)?;
        Ok(())
    }

    fn capture_modes(&self) -> Result<Vec<String>> {
        Ok(self.modes.clone())
    }
}

/// A service root with a Cube pool and stand-in tools.
pub struct Root {
    directory: tempfile::TempDir,
    pub script: Arc<Script>,
}

impl Default for Root {
    fn default() -> Self {
        Self::new()
    }
}

impl Root {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("service/cube")).unwrap();
        for tool in ["cube", "bazel", "jj"] {
            fs::write(directory.path().join(tool), b"").unwrap();
        }
        Self {
            directory,
            script: Arc::default(),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    pub fn config(&self, limits: Limits) -> Config {
        Config {
            service_root: self.path("service"),
            tools: Tools {
                cube: self.path("cube"),
                bazel: self.path("bazel"),
                jj: self.path("jj"),
                window: None,
            },
            metrics_dir: Some(self.path("metrics")),
            limits,
            allowed_repositories: None,
        }
    }

    pub fn open(&self, limits: Limits) -> Arc<Jobs> {
        self.open_with_modes(limits, CAPTURE_MODES.iter().map(|mode| (*mode).into()).collect())
    }

    pub fn open_with_modes(&self, limits: Limits, modes: Vec<String>) -> Arc<Jobs> {
        Arc::new(
            Jobs::open(
                self.config(limits),
                Box::new(Threads {
                    script: self.script.clone(),
                    modes,
                }),
            )
            .unwrap(),
        )
    }
}

pub fn plan(capture: &str) -> Vec<u8> {
    format!(
        r#"{{"version":1,
        "build":{{"targets":["//app:app"],"artifacts":{{"app":{{"target":"//app:app","kind":"app_bundle","path":"App.app"}}}}}},
        "states":[{{"name":"default",
            "app":{{"executable":{{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"}},"cwd":"."}},
            "capture":{capture},"output_png":"default.png","timeout_ms":5000}}]}}"#
    )
    .into_bytes()
}

/// A valid request; change it and [`seal`] it again for other cases.
pub fn request(uuid: u8) -> SubmitJobRequest {
    seal(SubmitJobRequest {
        request_uuid: format!("00000000-0000-4000-8000-0000000000{uuid:02x}"),
        source: Some(PinnedSource {
            repository: "mono".into(),
            commit_sha: "a".repeat(40),
            ..Default::default()
        }),
        plan_json: plan(r#"{"mode":"app_produced"}"#),
        deadlines: Some(Deadlines {
            absolute_unix_ms: now_ms() + 600_000,
            preparation_ms: 60_000,
            build_ms: 60_000,
            capture_ms: 60_000,
            cleanup_ms: 60_000,
        }),
        ..Default::default()
    })
}

pub fn seal(mut request: SubmitJobRequest) -> SubmitJobRequest {
    request.canonical_request_hash = request_hash(&request);
    request
}

pub fn by_id(job: &Job) -> JobReference {
    JobReference {
        key: Some(Key::JobId(job.job_id.clone())),
    }
}

pub fn by_uuid(request: &SubmitJobRequest) -> JobReference {
    JobReference {
        key: Some(Key::RequestUuid(request.request_uuid.clone())),
    }
}

pub fn wait_for(jobs: &Jobs, reference: &JobReference, state: JobState) -> Job {
    let give_up = Instant::now() + WAIT;
    loop {
        jobs.tick();
        let job = jobs.get(CLIENT, reference).unwrap();
        if job.state() == state {
            return job;
        }
        assert!(Instant::now() < give_up, "wanted {state:?}, stuck at {job:?}");
        thread::sleep(Duration::from_millis(10));
    }
}
