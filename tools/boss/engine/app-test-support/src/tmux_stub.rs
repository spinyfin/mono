//! Shared stubbed [`CommandRunner`]s for tmux tests, so teardown,
//! pane-delivery, probe-interrupt, and probe-dispatch fixtures don't each
//! hand-roll their own copy — mirroring [`boss_engine_runtime::tmux_adoption`]'s
//! `FakeTmuxServer` pattern.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use boss_tmux::{CommandOutput, CommandRunner, Tmux};

/// Scripted `tmux` replies in exact call order. Panics on an unexpected
/// call, which is what makes "no kill-session was issued" assertable —
/// a refused teardown that nonetheless tried to kill fails the test by
/// running out of scripted replies.
#[derive(Default)]
pub struct StubRunner {
    outcomes: StdMutex<VecDeque<CommandOutput>>,
    calls: StdMutex<Vec<Vec<String>>>,
    pause: StdMutex<Option<Arc<ProbePause>>>,
    real_processes: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
pub struct ProbePause {
    pub entered: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

impl StubRunner {
    pub fn replies(replies: impl IntoIterator<Item = CommandOutput>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: StdMutex::new(replies.into_iter().collect()),
            calls: StdMutex::new(Vec::new()),
            pause: StdMutex::new(None),
            real_processes: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    /// Keep tmux scripted while exercising actual ownership registration and
    /// TERM/KILL for a child created by this fixture.
    pub fn own_process(&self, pid: i64, token: &str) {
        let output = std::process::Command::new("python3")
            .args(["-c", boss_worker_processes::SCRIPT, "--register", &pid.to_string()])
            .env("BOSS_SPAWN_TOKEN", token)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        self.real_processes.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn pause_next(&self) -> Arc<ProbePause> {
        let pause = Arc::new(ProbePause::default());
        *self.pause.lock().unwrap() = Some(pause.clone());
        pause
    }
}

#[async_trait::async_trait]
impl CommandRunner for StubRunner {
    fn manages_host_processes(&self) -> bool {
        self.real_processes.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn run(&self, _program: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        assert!(cwd.is_none());
        let pause = self.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.resume.notified().await;
        }
        self.calls
            .lock()
            .unwrap()
            .push(args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect());
        Ok(self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .expect("stub runner received an unexpected tmux command"))
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        _stdin: &[u8],
    ) -> std::io::Result<CommandOutput> {
        self.run(program, args, cwd).await
    }
}

pub fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        success: true,
        code: Some(0),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

pub fn failure(stderr: &str) -> CommandOutput {
    CommandOutput {
        success: false,
        code: Some(1),
        stdout: String::new(),
        stderr: stderr.to_owned(),
    }
}

/// Spawn token shared by live-delivery fixtures and `register_tmux_identity_for_test`.
pub const TEST_SPAWN_TOKEN: &str = "tok-test";

/// How `capture-pane` answers. Empty is the default so unconfirmed-delivery
/// tests wait out the verify window instead of matching the engine's own paste.
#[derive(Clone)]
enum CaptureBehavior {
    AfterInterrupt(&'static str),
    /// Computed from (text writes so far, interrupt keys so far).
    Computed(Arc<dyn Fn(usize, usize) -> String + Send + Sync>),
    /// Each entry is what the pane shows once that many interrupt keys have
    /// been sent; the last entry holds from then on.
    ByInterruptCount(&'static [&'static str]),
    Empty,
    Fixed(&'static str),
    EchoLastPaste,
    Paused(Arc<ProbePause>),
    PausedKey(Arc<ProbePause>),
}

#[derive(Clone, Copy)]
enum PaneLiveness {
    Alive,
    /// Alive, and left in a tmux mode (someone scrolled the pane).
    AliveInMode,
    SessionGone,
    PaneDead,
}

/// The mocked tmux facts a [`RecordingPaneRunner`] answers with. Kept as its
/// own type so the runner stays under the project's named-field threshold.
struct RecordingPaneState {
    session_name: String,
    spawn_token: String,
    liveness: PaneLiveness,
    foreground_process: String,
    capture: CaptureBehavior,
}

/// Recording tmux runner for pane-delivery tests. Answers list-sessions, token,
/// pane-dead, send-keys, and capture-pane. Capture is empty by default; call
/// [`Self::echo_last_paste`] when a test needs confirmation without waiting
/// out the verify timeout.
pub struct RecordingPaneRunner {
    state: RecordingPaneState,
    calls: StdMutex<Vec<Vec<String>>>,
    stdin: StdMutex<Vec<Vec<u8>>>,
    on_text_write: StdMutex<Option<Box<dyn Fn() + Send + Sync>>>,
    pub started: tokio::sync::Notify,
}

impl RecordingPaneRunner {
    pub fn new(session_name: impl Into<String>) -> Self {
        Self::alive("claude", session_name)
    }

    /// A live pane whose session exists and is not reported dead.
    /// `foreground_process` may or may not match the run's driver binary,
    /// which by itself must never be treated as death evidence.
    pub fn alive(foreground_process: impl Into<String>, session_name: impl Into<String>) -> Self {
        Self::with_spawn_token(foreground_process, session_name, PaneLiveness::Alive, TEST_SPAWN_TOKEN)
    }

    /// A live pane that someone scrolled into copy-mode, where tmux consumes
    /// the keys sent to it.
    pub fn in_copy_mode(session_name: impl Into<String>) -> Self {
        Self::with_spawn_token("claude", session_name, PaneLiveness::AliveInMode, TEST_SPAWN_TOKEN)
    }

    /// A pane whose tmux session no longer exists at all.
    pub fn session_gone(session_name: impl Into<String>) -> Self {
        Self::with_spawn_token("", session_name, PaneLiveness::SessionGone, TEST_SPAWN_TOKEN)
    }

    /// A pane whose session exists but tmux itself reports `#{pane_dead}`.
    pub fn pane_reported_dead(session_name: impl Into<String>) -> Self {
        Self::with_spawn_token("", session_name, PaneLiveness::PaneDead, TEST_SPAWN_TOKEN)
    }

    /// A pane whose session name is present, but whose live spawn token no
    /// longer matches the run row — the session was recycled.
    pub fn spawn_token_mismatch(session_name: impl Into<String>) -> Self {
        Self::with_spawn_token("claude", session_name, PaneLiveness::Alive, "tok-other")
    }

    pub fn with_identity(session_name: impl Into<String>, spawn_token: impl Into<String>) -> Self {
        Self::with_spawn_token("claude", session_name, PaneLiveness::Alive, spawn_token)
    }

    fn with_spawn_token(
        foreground_process: impl Into<String>,
        session_name: impl Into<String>,
        liveness: PaneLiveness,
        spawn_token: impl Into<String>,
    ) -> Self {
        Self {
            state: RecordingPaneState {
                session_name: session_name.into(),
                spawn_token: spawn_token.into(),
                liveness,
                foreground_process: foreground_process.into(),
                capture: CaptureBehavior::Empty,
            },
            calls: StdMutex::new(Vec::new()),
            stdin: StdMutex::new(Vec::new()),
            on_text_write: StdMutex::new(None),
            started: tokio::sync::Notify::new(),
        }
    }

    pub fn pause_capture(mut self, pause: Arc<ProbePause>) -> Self {
        self.state.capture = CaptureBehavior::Paused(pause);
        self
    }

    pub fn pause_interrupt(mut self, pause: Arc<ProbePause>) -> Self {
        self.state.capture = CaptureBehavior::PausedKey(pause);
        self
    }

    pub fn capture_text(mut self, text: &'static str) -> Self {
        self.state.capture = CaptureBehavior::Fixed(text);
        self
    }

    pub fn dialog_after_interrupt(mut self, text: &'static str) -> Self {
        self.state.capture = CaptureBehavior::AfterInterrupt(text);
        self
    }

    /// A pane whose screen changes with each interrupt key it receives.
    pub fn capture_by_interrupt_count(mut self, screens: &'static [&'static str]) -> Self {
        self.state.capture = CaptureBehavior::ByInterruptCount(screens);
        self
    }

    /// A pane whose screen is derived from how many text writes and interrupt
    /// keys have gone out, for scenarios where a replacement turn changes what
    /// a fixed screen would say.
    pub fn capture_with(mut self, screen: impl Fn(usize, usize) -> String + Send + Sync + 'static) -> Self {
        self.state.capture = CaptureBehavior::Computed(Arc::new(screen));
        self
    }

    pub fn echo_last_paste(mut self) -> Self {
        self.state.capture = CaptureBehavior::EchoLastPaste;
        self
    }

    /// Fire `hook` once, the first time a text write (`load-buffer` or
    /// literal `send-keys -l`) is issued. Used to interleave teardown with
    /// an in-flight pane write.
    pub fn set_on_text_write(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.on_text_write.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    pub fn stdin(&self) -> Vec<Vec<u8>> {
        self.stdin.lock().unwrap().clone()
    }

    /// How many times Return was pressed: `send-keys <session> Enter`.
    pub fn return_presses(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.contains(&"send-keys".to_owned()) && call.last().map(String::as_str) == Some("Enter"))
            .count()
    }

    /// How many interrupt keystrokes (`send-keys <session> Escape|C-c`) were issued.
    pub fn escape_presses(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| {
                call.contains(&"send-keys".to_owned())
                    && matches!(call.last().map(String::as_str), Some("Escape" | "C-c"))
            })
            .count()
    }

    /// Whether any call carried prompt text into the pane, by either route
    /// `Tmux::send_keys` uses: `load-buffer` for multi-line text, literal
    /// `send-keys -l` chunks for single-line.
    pub fn wrote_text(&self) -> bool {
        self.calls().iter().any(|call| Self::call_is_text_write(call))
    }

    /// Every prompt text written into the pane, oldest first, by either route
    /// `Tmux::send_keys` uses. Multi-line text is one `load-buffer`. Single-line
    /// text arrives as literal `send-keys -l` chunks with dialog checks between
    /// them, so its chunks are joined and reported once the Return that ends
    /// the write is pressed: a reader never sees half a prompt.
    pub fn text_writes(&self) -> Vec<String> {
        let mut pasted = self.stdin().into_iter();
        let mut writes = Vec::new();
        let mut literal = String::new();
        for call in self.calls() {
            let sends_keys = call.iter().any(|arg| arg == "send-keys");
            if call.iter().any(|arg| arg == "load-buffer") {
                let bytes = pasted.next().expect("every load-buffer call records its stdin");
                writes.push(String::from_utf8(bytes).expect("paste is utf-8"));
            } else if sends_keys && call.iter().any(|arg| arg == "-l") {
                let text = call
                    .iter()
                    .position(|arg| arg == "--")
                    .and_then(|idx| call.get(idx + 1));
                literal.push_str(text.expect("a literal send-keys call carries its text after `--`"));
            } else if sends_keys && call.last().map(String::as_str) == Some("Enter") && !literal.is_empty() {
                writes.push(std::mem::take(&mut literal));
            }
        }
        writes
    }

    /// Last prompt text written into the pane: prefer non-empty recorded
    /// stdin, otherwise the most recent `send-keys -l -- <text>` argument.
    pub fn try_last_paste(&self) -> Option<String> {
        if let Some(stdin) = self.stdin().last()
            && !stdin.is_empty()
        {
            return Some(String::from_utf8(stdin.clone()).expect("paste is utf-8"));
        }
        for call in self.calls().iter().rev() {
            if call.iter().any(|arg| arg == "send-keys")
                && call.iter().any(|arg| arg == "-l")
                && let Some(idx) = call.iter().position(|arg| arg == "--")
                && let Some(text) = call.get(idx + 1)
            {
                return Some(text.clone());
            }
        }
        None
    }

    pub fn last_paste(&self) -> String {
        self.try_last_paste().unwrap_or_else(|| {
            panic!(
                "expected a tmux pane write; calls={:?} stdin={:?}",
                self.calls(),
                self.stdin()
            )
        })
    }

    fn call_is_text_write(call: &[String]) -> bool {
        call.iter().any(|arg| arg == "load-buffer")
            || (call.iter().any(|arg| arg == "send-keys") && call.iter().any(|arg| arg == "-l"))
    }

    fn maybe_fire_text_write(&self, recorded: &[String]) {
        if !Self::call_is_text_write(recorded) {
            return;
        }
        let hook = self.on_text_write.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn success(stdout: impl Into<String>) -> CommandOutput {
        CommandOutput {
            success: true,
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn response(&self, args: &[OsString]) -> CommandOutput {
        let args = args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>();
        if args.iter().any(|arg| arg == "list-sessions") {
            return Self::success(match self.state.liveness {
                PaneLiveness::SessionGone => String::new(),
                PaneLiveness::Alive | PaneLiveness::AliveInMode | PaneLiveness::PaneDead => {
                    format!("{}\t\n", self.state.session_name)
                }
            });
        }
        if args.iter().any(|arg| arg == "show-environment") {
            return Self::success(format!("BOSS_SPAWN_TOKEN={}\n", self.state.spawn_token));
        }
        if args.iter().any(|arg| arg == "#{pane_current_command}") {
            return Self::success(format!("{}\n", self.state.foreground_process));
        }
        if args.iter().any(|arg| arg == "#{pane_dead}") {
            return Self::success(match self.state.liveness {
                PaneLiveness::PaneDead => "1\n",
                PaneLiveness::Alive | PaneLiveness::AliveInMode | PaneLiveness::SessionGone => "0\n",
            });
        }
        if args.iter().any(|arg| arg == "#{pane_dead_status}") {
            return Self::success(match self.state.liveness {
                PaneLiveness::PaneDead => "1\n",
                PaneLiveness::Alive | PaneLiveness::AliveInMode | PaneLiveness::SessionGone => "",
            });
        }
        if args.iter().any(|arg| arg == "#{pane_in_mode}") {
            return Self::success(match self.state.liveness {
                PaneLiveness::AliveInMode => "1\n",
                PaneLiveness::Alive | PaneLiveness::PaneDead | PaneLiveness::SessionGone => "0\n",
            });
        }
        if args.iter().any(|arg| arg == "capture-pane") {
            return match &self.state.capture {
                CaptureBehavior::AfterInterrupt(text) => {
                    Self::success(if self.escape_presses() > 0 { text } else { "" })
                }
                CaptureBehavior::ByInterruptCount(screens) => {
                    Self::success(screens[self.escape_presses().min(screens.len() - 1)])
                }
                CaptureBehavior::Computed(screen) => {
                    let text_writes = self
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|call| call.iter().any(|arg| arg == "load-buffer"))
                        .count();
                    Self::success(screen(text_writes, self.escape_presses()))
                }
                CaptureBehavior::Empty | CaptureBehavior::Paused(_) | CaptureBehavior::PausedKey(_) => {
                    Self::success("")
                }
                CaptureBehavior::Fixed(text) => Self::success(*text),
                // `Tmux::send_keys` writes text by `load-buffer` paste or
                // `send-keys -l`; echo whichever was last so single-line
                // writes are visible to the verify window.
                CaptureBehavior::EchoLastPaste => Self::success(self.try_last_paste().unwrap_or_default()),
            };
        }
        Self::success("")
    }
}

#[async_trait::async_trait]
impl CommandRunner for RecordingPaneRunner {
    async fn run(&self, _program: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        assert!(cwd.is_none());
        let recorded: Vec<String> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        self.calls.lock().unwrap().push(recorded.clone());
        self.maybe_fire_text_write(&recorded);
        self.started.notify_one();
        if recorded.iter().any(|arg| arg == "capture-pane")
            && let CaptureBehavior::Paused(pause) = &self.state.capture
        {
            pause.entered.notify_one();
            pause.resume.notified().await;
        }
        if recorded.last().is_some_and(|key| key == "Escape" || key == "C-c")
            && let CaptureBehavior::PausedKey(pause) = &self.state.capture
        {
            pause.entered.notify_one();
            pause.resume.notified().await;
        }
        Ok(self.response(args))
    }

    async fn run_with_stdin(
        &self,
        _program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        stdin: &[u8],
    ) -> std::io::Result<CommandOutput> {
        assert!(cwd.is_none());
        let recorded: Vec<String> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        self.calls.lock().unwrap().push(recorded.clone());
        self.stdin.lock().unwrap().push(stdin.to_vec());
        self.maybe_fire_text_write(&recorded);
        self.started.notify_one();
        Ok(self.response(args))
    }
}

pub fn tmux_with_runner(runner: Arc<RecordingPaneRunner>) -> Tmux {
    Tmux::with_runner_and_socket("/usr/bin/tmux", runner, boss_tmux::TEST_SOCKET_PATH).unwrap()
}

pub fn fake_tmux(replies: impl IntoIterator<Item = CommandOutput>) -> (Tmux, Arc<StubRunner>) {
    let runner = StubRunner::replies(replies);
    (
        Tmux::with_runner_and_socket("/opt/homebrew/bin/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap(),
        runner,
    )
}

/// Give a teardown fixture the same durable identity a successful spawn writes.
/// The scripted server verifies the token twice before the real process reap.
pub fn install_teardown(server: &dyn crate::worker_fixture::WorkerFixture, execution_id: &str, pane_pid: i64) {
    let db = server.work_db();
    if db.list_runs(execution_id).unwrap().is_empty() {
        db.create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(execution_id)
                .agent_id("worker-1")
                .build(),
        )
        .unwrap();
    }
    let token = format!("token-{execution_id}");
    assert!(
        db.record_tmux_spawn_intent_for_execution(
            execution_id,
            boss_tmux::TEST_SOCKET_PATH,
            "boss-test-worker",
            &token
        )
        .unwrap()
    );
    assert!(
        db.record_tmux_session_created_for_execution(execution_id, &token, pane_pid)
            .unwrap()
    );
    let env = format!("BOSS_SPAWN_TOKEN={token}\n");
    let (tmux, runner) = fake_tmux([ok(&env), ok("0"), ok(&env), ok(""), ok("")]);
    if pane_pid > 1 && unsafe { libc::getpgid(pane_pid as i32) } > 0 {
        runner.own_process(pane_pid, &token);
    }
    server.set_tmux_override_for_test(tmux);
}

pub fn seed_teardown(server: &dyn crate::worker_fixture::WorkerFixture) -> String {
    let product = boss_engine_runtime::test_support::create_product(server.work_db());
    let item = boss_engine_runtime::test_support::create_active_chore(server.work_db(), &product, "tmux worker");
    let execution = boss_engine_runtime::test_support::create_old_execution(server.work_db(), &item);
    install_teardown(server, &execution, 4_194_303);
    execution
}
