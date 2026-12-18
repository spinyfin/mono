//! Window-capture driver adapter, with shell stand-ins for the app, driver,
//! signed helper and codesign. No GUI session or privacy grant is involved.
mod support;

use std::fs;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;

use capture_runner::driver::WindowFailure;
use capture_runner::ownership::now_ms;
use serde_json::{Value, json};
use support::script;
use workspace_procs::{SystemWorkspaceProcessTable, WorkspaceProcessTable};

const SIGNAL: &str =
    r#"printf '{"event":"ready","windows":[{"identifier":"main","window_id":7}]}\n' > "$CAPTURE_CONTROL_PIPE""#;
const OK_REPORT: &str = r#"{"status":"ok","window_id":7,"width":4,"height":2}"#;

/// A job whose app, driver and helper are shell stand-ins.
struct Job(support::Job);

impl Deref for Job {
    type Target = support::Job;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Job {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Job {
    fn new() -> Self {
        let job = Self(support::Job::with_helper(None));
        // A PNG header for a 4x2 image.
        let root = job.root();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend([0, 0, 0, 4, 0, 0, 0, 2]);
        fs::write(root.join("image.png"), png).unwrap();
        fs::write(root.join("launches"), "").unwrap();
        script(
            &job.workspace.join("app"),
            &format!("echo $$ >> '{}'\nexec /bin/sleep 30", root.join("launches").display()),
        );
        script(&job.workspace.join("driver"), SIGNAL);
        job.helper(&job.copy_image(), OK_REPORT, 0);
        job
    }

    fn root(&self) -> PathBuf {
        self.workspace.parent().unwrap().to_owned()
    }

    fn copy_image(&self) -> String {
        format!("cat '{}' > \"$out\"", self.root().join("image.png").display())
    }

    /// A helper that logs its arguments, runs `effect` with `$out` set to the
    /// requested output, then prints `report`.
    fn helper(&self, effect: &str, report: &str, status: i32) {
        script(
            &self.root().join("helper"),
            &format!(
                "printf '%s ' \"$@\" >> '{log}'\necho >> '{log}'\nout=\nwhile [ $# -gt 0 ]; do\n  \
                 if [ \"$1\" = --output ]; then out=$2; fi\n  shift\ndone\n{effect}\necho '{report}'\nexit {status}",
                log = self.root().join("helper-args").display(),
            ),
        );
    }

    fn driver(&self, body: &str) {
        script(&self.root().join("workspace/driver"), body);
    }

    fn lines(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.root().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Capture, after which no launched app may survive.
    fn capture(&mut self, states: &[Value]) -> anyhow::Result<()> {
        let result = self.0.capture(states);
        for pid in self.lines("launches") {
            assert!(
                SystemWorkspaceProcessTable.snapshot(pid.parse().unwrap()).is_err(),
                "app {pid} outlived the job"
            );
        }
        result
    }

    /// The named failure of a single state, which must leave no image.
    fn failure(&mut self, state: Value) -> (String, String) {
        let error = self.capture(&[state]).unwrap_err();
        let failure = error
            .downcast_ref::<WindowFailure>()
            .unwrap_or_else(|| panic!("unnamed failure: {error:#}"));
        (failure.code.clone(), failure.detail.clone())
    }
}

fn state(name: &str, window: Value) -> Value {
    json!({
        "name": name,
        "app": {"executable": {"kind": "path", "root": "workspace", "path": "app"}, "cwd": "."},
        "capture": {
            "mode": "window",
            "driver": {
                "executable": {"kind": "path", "root": "workspace", "path": "driver"},
                "argv": [{"kind": "path", "root": "output", "path": format!("{name}.png")}],
                "cwd": ".",
            },
            "window": window,
        },
        "output_png": format!("{name}.png"),
        "timeout_ms": 20_000,
    })
}

fn by_identifier() -> Value {
    json!({"kind": "identifier", "value": "main"})
}

fn by_title() -> Value {
    json!({"kind": "exact_title", "value": "Main"})
}

#[test]
fn captures_the_selected_window_of_the_launched_app() {
    let mut job = Job::new();
    let mut second = state("second", by_title());
    second["reuse_previous_app"] = json!(true);
    job.capture(&[state("first", by_identifier()), second, state("third", by_identifier())])
        .unwrap();

    for name in ["first", "second", "third"] {
        assert!(job.record.output.join(format!("{name}.png")).is_file());
    }
    // The second state reused the first app; the third launched its own.
    let apps = job.lines("launches");
    assert_eq!(apps.len(), 2, "{apps:?}");
    let calls = job.lines("helper-args");
    let expected = [
        (&apps[0], "--window-id 7"),
        (&apps[0], "--title Main"),
        (&apps[1], "--window-id 7"),
    ];
    assert_eq!(calls.len(), expected.len(), "{calls:?}");
    for (call, (pid, selector)) in calls.iter().zip(expected) {
        assert!(call.starts_with(&format!("capture --pid {pid} {selector} ")), "{call}");
    }
}

#[test]
fn identifier_must_name_exactly_one_window() {
    for (windows, code) in [
        ("[]", "window_not_found"),
        (
            r#"[{"identifier":"main","window_id":7},{"identifier":"main","window_id":8}]"#,
            "window_ambiguous",
        ),
    ] {
        let mut job = Job::new();
        job.driver(&format!(
            r#"echo '{{"event":"ready","windows":{windows}}}' > "$CAPTURE_CONTROL_PIPE""#
        ));
        assert_eq!(job.failure(state("one", by_identifier())).0, code);
        assert!(job.lines("helper-args").is_empty());
    }
}

#[test]
fn helper_failures_keep_their_names() {
    for code in [
        "screen_recording_denied",
        "gui_session_unavailable",
        "window_ambiguous",
        "window_not_found",
        "capture_timeout",
    ] {
        let mut job = Job::new();
        job.helper(
            "",
            &format!(r#"{{"status":"error","code":"{code}","message":"remedy"}}"#),
            1,
        );
        assert_eq!(job.failure(state("one", by_title())), (code.into(), "remedy".into()));
        assert!(!job.record.output.join("one.png").exists());
    }
}

#[test]
fn signature_mismatch_launches_nothing() {
    let mut job = Job::new();
    script(&job.root().join("codesign"), "echo 'not satisfied' >&2\nexit 3");
    let (code, detail) = job.failure(state("one", by_title()));
    assert_eq!(code, "signature_mismatch");
    assert!(detail.contains("sign-boss-app.sh sign-tool"), "{detail}");
    assert!(job.lines("launches").is_empty());
    assert!(job.lines("helper-args").is_empty());
}

#[test]
fn window_capture_needs_an_installed_helper() {
    let mut job = Job::new();
    fs::remove_file(job.root().join("helper")).unwrap();
    assert_eq!(job.failure(state("one", by_title())).0, "capture_helper_unavailable");

    let mut job = Job::new();
    job.host.window = None;
    assert_eq!(job.failure(state("one", by_title())).0, "capture_helper_unavailable");
    assert!(job.lines("launches").is_empty());
}

#[test]
fn readiness_requires_the_signal_and_a_successful_driver() {
    let image_without_signal = |job: &Job| format!("cat '{}' > \"$1\"", job.root().join("image.png").display());

    let mut job = Job::new();
    job.driver(&image_without_signal(&job));
    assert_eq!(job.failure(state("one", by_title())).0, "driver_not_ready");

    let mut job = Job::new();
    job.driver(&format!("{}\n{SIGNAL}", image_without_signal(&job)));
    assert_eq!(job.failure(state("one", by_title())).0, "driver_protocol");

    let mut job = Job::new();
    job.driver(&format!("{SIGNAL}\nexit 4"));
    assert_eq!(job.failure(state("one", by_title())).0, "driver_failed");

    let mut job = Job::new();
    job.driver(r#"echo ready > "$CAPTURE_CONTROL_PIPE""#);
    assert_eq!(job.failure(state("one", by_title())).0, "driver_protocol");
    assert!(job.lines("helper-args").is_empty());
}

#[test]
fn driver_must_finish_before_the_state_deadline() {
    for body in ["exec /bin/sleep 30".to_owned(), format!("{SIGNAL}\nexec /bin/sleep 30")] {
        let mut job = Job::new();
        job.driver(&body);
        let mut state = state("one", by_title());
        state["timeout_ms"] = json!(3_000);
        assert_eq!(job.failure(state).0, "driver_timeout");
        assert!(job.lines("helper-args").is_empty());
    }
}

#[test]
fn the_capture_phase_bound_survives_helper_verification() {
    let mut job = Job::new();
    job.driver(&format!("/bin/sleep 8\n{SIGNAL}"));
    // Tighter than both the state's own timeout and the helper verification bound.
    job.record.phase_deadline_ms = now_ms() + 3_000;
    assert_eq!(job.failure(state("one", by_title())).0, "driver_timeout");
    assert!(job.lines("helper-args").is_empty());
}

#[test]
fn an_app_that_exits_fails_the_state() {
    let mut job = Job::new();
    script(&job.root().join("workspace/app"), "exit 0");
    job.driver("exec /bin/sleep 30");
    assert_eq!(job.failure(state("one", by_title())).0, "app_exited");
}

#[test]
fn helper_output_must_be_the_reported_png() {
    for effect in ["echo nonsense > \"$out\"".to_owned(), String::new()] {
        let mut job = Job::new();
        job.helper(&effect, OK_REPORT, 0);
        assert_eq!(job.failure(state("one", by_title())).0, "invalid_png");
    }
    let mut job = Job::new();
    job.helper(
        &job.copy_image(),
        r#"{"status":"ok","window_id":7,"width":9,"height":2}"#,
        0,
    );
    assert_eq!(job.failure(state("one", by_title())).0, "invalid_png");
}
