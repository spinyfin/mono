//! The generic window path against a real AppKit app and the real helper.
//!
//! Needs an unlocked console session with Screen Recording granted to whatever
//! macOS holds responsible for the helper, and puts windows on that screen, so
//! it is tagged `manual`. Without the grant every capture fails with
//! `screen_recording_denied`; nothing is skipped and no prompt is shown.
mod support;

use std::fs;

use capture_runner::driver::WindowFailure;
use serde_json::{Value, json};
use support::{Job, script};

fn job() -> Job {
    let job = Job::with_helper(Some(fs::canonicalize(env!("CAPTURE_HELPER")).unwrap()));
    fs::copy(env!("CAPTURE_FIXTURE"), job.workspace.join("app")).unwrap();
    script(
        &job.workspace.join("driver"),
        r#"ready="$TMPDIR/ready-$CAPTURE_STATE.json"
while [ ! -f "$ready" ]; do /bin/sleep 0.1; done
printf '{"event":"ready","windows":%s}\n' "$(/bin/cat "$ready")" > "$CAPTURE_CONTROL_PIPE""#,
    );
    script(&job.workspace.join("silent"), "exec /bin/sleep 30");
    job
}

fn state(name: &str, mode: &str, driver: &str, window: Value, timeout_ms: u64) -> Value {
    json!({
        "name": name,
        "app": {
            "executable": {"kind": "path", "root": "workspace", "path": "app"},
            "argv": [
                {"kind": "literal", "value": mode},
                {"kind": "path", "root": "scratch", "path": format!("ready-{name}.json")},
            ],
            "cwd": ".",
        },
        "capture": {
            "mode": "window",
            "driver": {"executable": {"kind": "path", "root": "workspace", "path": driver}, "cwd": "."},
            "window": window,
        },
        "output_png": format!("{name}.png"),
        "timeout_ms": timeout_ms,
    })
}

fn by_identifier(value: &str) -> Value {
    json!({"kind": "identifier", "value": value})
}

fn by_title(value: &str) -> Value {
    json!({"kind": "exact_title", "value": value})
}

fn failure(state: Value) -> String {
    let error = job().capture(&[state]).unwrap_err();
    match error.downcast_ref::<WindowFailure>() {
        Some(failure) => failure.code.clone(),
        None => panic!("unnamed failure: {error:#}"),
    }
}

#[test]
fn captures_the_fixture_window_only() {
    let mut job = job();
    job.capture(&[
        state("identifier", "single", "driver", by_identifier("main"), 20_000),
        state("title", "single", "driver", by_title("Capture Fixture"), 20_000),
    ])
    .unwrap();
    for name in ["identifier", "title"] {
        let png = fs::read(job.record.output.join(format!("{name}.png"))).unwrap();
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        // The fixture window is 320 points wide, at 1x or 2x; a display is not.
        assert!([320, 640].contains(&width), "{name} is {width} pixels wide");
    }
}

#[test]
fn ambiguous_and_missing_windows_fail() {
    for (mode, window, code) in [
        ("duplicate", by_title("Capture Fixture"), "window_ambiguous"),
        ("duplicate", by_identifier("main"), "window_ambiguous"),
        ("single", by_title("No Such Window"), "window_not_found"),
        ("single", by_identifier("absent"), "window_not_found"),
    ] {
        assert_eq!(failure(state("one", mode, "driver", window, 20_000)), code);
    }
}

#[test]
fn a_driver_that_never_signals_times_out() {
    let state = state("one", "single", "silent", by_identifier("main"), 3_000);
    assert_eq!(failure(state), "driver_timeout");
}
