//! Stateful terminal stand-in: literal paste, lost Return, cleanup and native admission.
use super::*;
use std::ffi::OsString;
use std::sync::Mutex;

pub(super) struct ResumeTerminal {
    pub recording: RecordingPaneRunner,
    fixture: Arc<KiroNativeFixture>,
    initial: &'static str,
    input: Mutex<String>,
    accept_return: Option<usize>,
}

impl ResumeTerminal {
    pub fn new(initial: &'static str, fixture: Arc<KiroNativeFixture>, accept_return: Option<usize>) -> Self {
        Self {
            recording: RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token"),
            fixture,
            initial,
            input: Mutex::new(String::new()),
            accept_return,
        }
    }
}

#[async_trait]
impl CommandRunner for ResumeTerminal {
    async fn run(&self, program: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        let mut output = self.recording.run(program, args, cwd).await?;
        let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        if args.iter().any(|arg| arg == "capture-pane") {
            output.stdout = if self.recording.wrote_text()
                || self
                    .recording
                    .calls()
                    .iter()
                    .any(|call| call.last().is_some_and(|key| key == "C-u"))
            {
                v3_composer(&self.input.lock().unwrap().replace("Continue", "Con\ntinue"))
            } else {
                self.initial.into()
            };
        }
        if args.iter().any(|arg| arg == "send-keys") {
            if args.iter().any(|arg| arg == "-l") {
                self.input.lock().unwrap().push_str(args.last().unwrap());
            } else if args.last().is_some_and(|key| key == "C-u") {
                self.input.lock().unwrap().clear();
            } else if args.last().is_some_and(|key| key == "Enter")
                && self.accept_return == Some(self.recording.return_presses())
            {
                let path = self.fixture.control.join("input-admission.json");
                let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                let input = self.input.lock().unwrap().clone();
                assert!(!input.is_empty());
                assert!(state["permitted"].is_string(), "native hook must have a reservation");
                let admitted = state["admitted"].as_u64().unwrap() + 1;
                state["permitted"] = serde_json::Value::Null;
                state["admitted"] = serde_json::json!(admitted);
                std::fs::write(path, state.to_string()).unwrap();
                self.fixture
                    .append("turn_start", &format!("continued-{admitted}"), None);
                self.input.lock().unwrap().clear();
            }
        }
        Ok(output)
    }
}

pub(super) fn v3_composer(input: &str) -> String {
    let prompt = if input.is_empty() {
        "›  ask a question or describe a task ↵".to_owned()
    } else {
        format!("›  {input}")
    };
    format!("boss-worker · claude-sonnet-5.5 · low · ◔ 0%\n{prompt}")
}

pub(super) fn install(state: &ServerState, runner: Arc<ResumeTerminal>) {
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(Tmux::with_runner_and_socket("/usr/bin/tmux", runner, boss_tmux::TEST_SOCKET_PATH).unwrap());
}
