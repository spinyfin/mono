use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use crate::runner::{Command, CommandOutput, CommandRunner, RunnerError};

pub(crate) const FAKE_ALTOOL_JWT: &str = "header.payload.signature";

pub(crate) const FAKE_ALTOOL_JWT_STDERR: &str = "\
Running altool at path '/Applications/Xcode.app/Contents/SharedFrameworks/ContentDelivery.framework/Resources/altool'...

header.payload.signature";

const NOW: SystemTime = SystemTime::UNIX_EPOCH;

/// Scriptable process runner for notes, upload, and finish tests.
pub(crate) struct FakeRunner {
    pub calls: RefCell<Vec<String>>,
    pub sleeps: RefCell<Vec<Duration>>,
    now: Cell<SystemTime>,
    git_shallow: Cell<bool>,
    origin_url: RefCell<String>,
    jwt_fail: Cell<bool>,
    jwt_calls: Cell<usize>,
    validate_fail: Cell<bool>,
    upload_fail: Cell<bool>,
    apps_json: RefCell<String>,
    build_list: RefCell<VecDeque<String>>,
    build_get: RefCell<VecDeque<String>>,
    localizations_json: RefCell<String>,
    mutations: RefCell<Vec<(String, String, String)>>,
    get_failures: RefCell<VecDeque<(&'static str, GetFailure)>>,
    mutation_failures: RefCell<VecDeque<u16>>,
    pub streamed: RefCell<Vec<String>>,
}

/// One scripted failure of a GET request.
#[derive(Clone, Copy)]
pub(crate) enum GetFailure {
    /// curl exits non-zero reporting this HTTP status (0: no response).
    Status(u16),
    /// The process runner gives up on curl.
    Timeout,
}

impl Default for FakeRunner {
    fn default() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            sleeps: RefCell::new(Vec::new()),
            now: Cell::new(NOW),
            git_shallow: Cell::new(false),
            origin_url: RefCell::new("git@github.com:example/app.git".to_owned()),
            jwt_fail: Cell::new(false),
            jwt_calls: Cell::new(0),
            validate_fail: Cell::new(false),
            upload_fail: Cell::new(false),
            apps_json: RefCell::new(
                r#"{"data":[{"id":"app-id","attributes":{"bundleId":"org.example.App"}}]}"#.to_owned(),
            ),
            build_list: RefCell::new(VecDeque::from([r#"{"data":[{"id":"build-id"}]}"#.to_owned()])),
            build_get: RefCell::new(VecDeque::from([
                r#"{"data":{"id":"build-id","attributes":{"processingState":"VALID"}}}"#.to_owned(),
            ])),
            localizations_json: RefCell::new(r#"{"data":[]}"#.to_owned()),
            mutations: RefCell::new(Vec::new()),
            get_failures: RefCell::new(VecDeque::new()),
            mutation_failures: RefCell::new(VecDeque::new()),
            streamed: RefCell::new(Vec::new()),
        }
    }
}

impl FakeRunner {
    pub(crate) fn shallow(self) -> Self {
        self.git_shallow.set(true);
        self
    }

    pub(crate) fn origin(self, url: &str) -> Self {
        *self.origin_url.borrow_mut() = url.to_owned();
        self
    }

    pub(crate) fn jwt_fail(self) -> Self {
        self.jwt_fail.set(true);
        self
    }

    pub(crate) fn validate_fail(self) -> Self {
        self.validate_fail.set(true);
        self
    }

    pub(crate) fn upload_fail(self) -> Self {
        self.upload_fail.set(true);
        self
    }

    pub(crate) fn no_app(self) -> Self {
        *self.apps_json.borrow_mut() = r#"{"data":[]}"#.to_owned();
        self
    }

    pub(crate) fn sibling_app_listed_first(self) -> Self {
        *self.apps_json.borrow_mut() = r#"{"data":[{"id":"beta-id","attributes":{"bundleId":"org.example.App.beta"}},{"id":"app-id","attributes":{"bundleId":"org.example.App"}}]}"#.to_owned();
        self
    }

    /// Fail the next GET whose path ends with `path`. Failures for one path
    /// are used in the order they were added.
    pub(crate) fn fail_get(self, path: &'static str, failure: GetFailure) -> Self {
        self.get_failures.borrow_mut().push_back((path, failure));
        self
    }

    pub(crate) fn fail_mutation(self, status: u16) -> Self {
        self.mutation_failures.borrow_mut().push_back(status);
        self
    }

    pub(crate) fn builds_appear_after_empty(self) -> Self {
        *self.build_list.borrow_mut() = VecDeque::from([
            r#"{"data":[]}"#.to_owned(),
            r#"{"data":[{"id":"build-id"}]}"#.to_owned(),
        ]);
        self
    }

    pub(crate) fn never_appears(self) -> Self {
        *self.build_list.borrow_mut() = VecDeque::from([r#"{"data":[]}"#.to_owned()]);
        self
    }

    pub(crate) fn existing_en_us(self, localization_id: &str) -> Self {
        *self.localizations_json.borrow_mut() =
            format!(r#"{{"data":[{{"id":"{localization_id}","attributes":{{"locale":"en-US"}}}}]}}"#);
        self
    }

    pub(crate) fn processing_states(self, states: &[&str]) -> Self {
        *self.build_get.borrow_mut() = states
            .iter()
            .map(|state| format!(r#"{{"data":{{"id":"build-id","attributes":{{"processingState":"{state}"}}}}}}"#))
            .collect();
        self
    }

    pub(crate) fn jwt_calls(&self) -> usize {
        self.jwt_calls.get()
    }

    pub(crate) fn mutations(&self) -> Vec<(String, String, String)> {
        self.mutations.borrow().clone()
    }

    pub(crate) fn has_call_prefix(&self, prefix: &str) -> bool {
        self.calls.borrow().iter().any(|call| call.starts_with(prefix))
    }

    pub(crate) fn has_call_containing(&self, needle: &str) -> bool {
        self.calls.borrow().iter().any(|call| call.contains(needle))
    }

    fn handle_git(&self, command: &Command) -> Option<Result<CommandOutput, RunnerError>> {
        if command.program != "git" {
            return None;
        }
        if command
            .args
            .windows(2)
            .any(|w| w == ["rev-parse", "--is-shallow-repository"])
        {
            let value = if self.git_shallow.get() { "true\n" } else { "false\n" };
            return Some(Ok(CommandOutput::ok(value)));
        }
        if command.args.windows(2).any(|w| w == ["fetch", "--unshallow"]) {
            self.git_shallow.set(false);
            return Some(Ok(CommandOutput::ok("")));
        }
        if command.args.windows(2).any(|w| w == ["remote", "get-url"]) {
            return Some(Ok(CommandOutput::ok(format!("{}\n", self.origin_url.borrow()))));
        }
        None
    }

    fn handle_altool(&self, command: &Command) -> Option<Result<CommandOutput, RunnerError>> {
        if command.program != "xcrun" || command.args.first().map(String::as_str) != Some("altool") {
            return None;
        }
        if command.args.iter().any(|arg| arg == "--generate-jwt") {
            self.jwt_calls.set(self.jwt_calls.get() + 1);
            if self.jwt_fail.get() {
                return Some(Ok(CommandOutput {
                    success: false,
                    stdout: FAKE_ALTOOL_JWT.to_owned(),
                    stderr: FAKE_ALTOOL_JWT_STDERR.to_owned(),
                }));
            }
            return Some(Ok(CommandOutput::ok_stderr(FAKE_ALTOOL_JWT_STDERR)));
        }
        if command.args.iter().any(|arg| arg == "--validate-app") {
            if self.validate_fail.get() {
                return Some(Ok(CommandOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "validation failed\n".to_owned(),
                }));
            }
            return Some(Ok(CommandOutput::ok("No errors validating archive.\n")));
        }
        if command.args.iter().any(|arg| arg == "--upload-app") {
            if self.upload_fail.get() {
                return Some(Ok(CommandOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "upload failed\n".to_owned(),
                }));
            }
            return Some(Ok(CommandOutput::ok("No errors uploading archive.\n")));
        }
        None
    }

    fn handle_curl(&self, command: &Command) -> Option<Result<CommandOutput, RunnerError>> {
        if command.program != "curl" {
            return None;
        }
        let url = command.args.last()?.as_str();
        if let Some(method_index) = command.args.iter().position(|arg| arg == "-X") {
            let method = command.args.get(method_index + 1).cloned().unwrap_or_default();
            let payload = command
                .args
                .windows(2)
                .find_map(|window| (window[0] == "-d").then(|| window[1].clone()))
                .unwrap_or_default();
            if url.contains("/betaBuildLocalizations") {
                if method == "POST" {
                    *self.localizations_json.borrow_mut() =
                        r#"{"data":[{"id":"loc-new","attributes":{"locale":"en-US"}}]}"#.to_owned();
                }
                self.mutations.borrow_mut().push((method, url.to_owned(), payload));
                if let Some(status) = self.mutation_failures.borrow_mut().pop_front() {
                    return Some(Ok(CommandOutput {
                        success: false,
                        stdout: format!("\n{status:03}"),
                        stderr: "response lost after write".to_owned(),
                    }));
                }
                return Some(Ok(CommandOutput::ok("")));
            }
            return Some(Err(RunnerError::new(format!("unexpected mutate URL: {url}"))));
        }
        let path = url.split('?').next().unwrap_or(url);
        let failure = {
            let mut failures = self.get_failures.borrow_mut();
            let index = failures.iter().position(|(suffix, _)| path.ends_with(suffix));
            index.and_then(|index| failures.remove(index))
        };
        match failure {
            Some((_, GetFailure::Status(status))) => {
                return Some(Ok(CommandOutput {
                    success: false,
                    stdout: format!("\n{status:03}"),
                    stderr: "curl: scripted failure\n".to_owned(),
                }));
            }
            Some((_, GetFailure::Timeout)) => return Some(Err(RunnerError::new("curl timed out"))),
            None => {}
        }
        if url.contains("/apps?") {
            return Some(Ok(CommandOutput::ok(self.apps_json.borrow().clone())));
        }
        if url.contains("/builds?") {
            let mut queue = self.build_list.borrow_mut();
            let body = queue.pop_front().unwrap_or_else(|| r#"{"data":[]}"#.to_owned());
            if queue.is_empty() {
                queue.push_back(body.clone());
            }
            return Some(Ok(CommandOutput::ok(body)));
        }
        if url.contains("/betaBuildLocalizations?") {
            return Some(Ok(CommandOutput::ok(self.localizations_json.borrow().clone())));
        }
        if url.contains("/builds/") && !url.contains("betaBuildLocalizations") {
            let mut queue = self.build_get.borrow_mut();
            let body = queue.pop_front().unwrap_or_else(|| {
                r#"{"data":{"id":"build-id","attributes":{"processingState":"PROCESSING"}}}"#.to_owned()
            });
            if queue.is_empty() {
                queue.push_back(body.clone());
            }
            return Some(Ok(CommandOutput::ok(body)));
        }
        Some(Err(RunnerError::new(format!(
            "unexpected App Store Connect URL: {url}"
        ))))
    }
}

impl CommandRunner for FakeRunner {
    fn run_streaming(&self, command: &Command, _timeout: Duration) -> Result<bool, RunnerError> {
        self.streamed.borrow_mut().push(command.line());
        Ok(self.run(command)?.success)
    }

    fn run(&self, command: &Command) -> Result<CommandOutput, RunnerError> {
        self.calls.borrow_mut().push(command.line());
        if let Some(result) = self.handle_git(command) {
            return result;
        }
        if let Some(result) = self.handle_altool(command) {
            return result;
        }
        if let Some(result) = self.handle_curl(command) {
            // Stand in for curl's `-w` status line on successful requests.
            return result.map(|mut output| {
                if output.success {
                    output.stdout.push_str("\n200");
                }
                output
            });
        }
        Err(RunnerError::new(format!("unexpected command: {}", command.line())))
    }

    fn sleep(&self, duration: Duration) {
        self.sleeps.borrow_mut().push(duration);
        if let Some(next) = self.now.get().checked_add(duration) {
            self.now.set(next);
        }
    }

    fn now(&self) -> SystemTime {
        self.now.get()
    }
}
