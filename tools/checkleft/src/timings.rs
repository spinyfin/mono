//! Opt-in wall-clock accounting for one `checkleft` invocation (`--timings`).
//!
//! A run that is slow says nothing about why: checks run concurrently, several
//! of them drive `bazel`, and a Bazel command can spend its whole life waiting
//! for another command on the same server. This module records where the time
//! went so the answer is in the output instead of in a profiler:
//!
//! - **phases** — the sequential steps of the run (change detection, runner
//!   setup, changeset resolution, the checks themselves);
//! - **checks** — each check's own wall clock (they overlap, so they do not
//!   sum to the run);
//! - **spans** — what a check spent that time on: every subprocess it started
//!   and the host-side steps that are not the check's own logic (loading the
//!   wasm component, building and removing its sandbox, waiting for a tool
//!   another check is already resolving).
//!
//! A Bazel subprocess is also marked when Bazel reported that it waited for
//! another command or discarded its analysis cache. Both are costs the command
//! line cannot show and the two most common reasons a "cached" build is slow.
//!
//! Recording is off unless [`enable`] ran, and every entry point is then a
//! single atomic load, so the default path does no work and prints nothing.
//! The report is presentation-only: it never changes which checks run, what
//! they find, or the exit code.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::output::CheckResult;
use crate::progress::ProgressReporter;

/// Environment variable that turns the report on without a flag, for callers
/// that run `checkleft` on someone's behalf (a push gate, a CI wrapper).
pub const TIMINGS_ENV_VAR: &str = "CHECKLEFT_TIMINGS";

/// Spans recorded outside any check and outside any phase land here.
const RUN_SCOPE: &str = "(outside any phase)";

/// Host-side steps shorter than this are not reported, and checks that took
/// less than this (with no reported step) are counted instead of listed. The
/// report explains seconds; lines about a few milliseconds only bury that.
const NEGLIGIBLE: Duration = Duration::from_millis(5);

static ENABLED: AtomicBool = AtomicBool::new(false);
static RECORDER: OnceLock<Mutex<Recorder>> = OnceLock::new();

thread_local! {
    #[cfg(test)]
    static TEST_RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
    static CURRENT_CHECK: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// True when `value` (the content of [`TIMINGS_ENV_VAR`]) asks for the report.
pub fn env_requests_timings(value: Option<&str>) -> bool {
    matches!(value, Some(value) if !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false"))
}

/// Start recording. `started` is when the process began, so the report's total
/// covers work done before the flag was parsed.
pub fn enable(started: Instant) {
    let _ = RECORDER.set(Mutex::new(Recorder::new(started)));
    ENABLED.store(true, Ordering::Release);
}

pub fn is_enabled() -> bool {
    #[cfg(test)]
    if TEST_RECORDER.with(|recorder| recorder.borrow().is_some()) {
        return true;
    }
    ENABLED.load(Ordering::Acquire)
}

fn with_recorder(f: impl FnOnce(&mut Recorder)) {
    #[cfg(test)]
    let f = match TEST_RECORDER.with(|recorder| {
        let mut recorder = recorder.borrow_mut();
        if let Some(recorder) = recorder.as_mut() {
            f(recorder);
            None
        } else {
            Some(f)
        }
    }) {
        Some(f) => f,
        None => return,
    };
    if !is_enabled() {
        return;
    }
    if let Some(recorder) = RECORDER.get() {
        f(&mut recorder.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    }
}

/// Capture only this test thread so concurrent tests retain inert timings.
#[cfg(test)]
pub(crate) fn capture_for_test(f: impl FnOnce()) -> String {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_RECORDER.with(|recorder| *recorder.borrow_mut() = None);
        }
    }
    TEST_RECORDER.with(|recorder| *recorder.borrow_mut() = Some(Recorder::new(Instant::now())));
    let _reset = Reset;
    f();
    TEST_RECORDER.with(|recorder| {
        let recorder = recorder.borrow();
        let recorder = recorder.as_ref().unwrap();
        recorder.render(recorder.started.elapsed())
    })
}

/// A sequential phase of the run; records its duration when dropped.
pub struct Phase {
    started: Instant,
}

/// Time a sequential phase of the run: `let _phase = timings::phase("…");`.
/// Until the guard drops, subprocesses and steps that do not belong to a check
/// (the VCS commands that resolve the changeset, for example) are listed under
/// this phase.
pub fn phase(name: &'static str) -> Phase {
    with_recorder(|recorder| recorder.begin_phase(name));
    Phase {
        started: Instant::now(),
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        with_recorder(|recorder| recorder.end_phase(elapsed));
    }
}

/// Run `f` with every span recorded on this thread attributed to `check_id`.
///
/// Check executors run synchronously on one thread, so a thread-local carries
/// the check from the runner down to the subprocess helper without threading a
/// parameter through every executor signature.
pub fn with_check<R>(check_id: &str, f: impl FnOnce() -> R) -> R {
    if !is_enabled() {
        return f();
    }
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT_CHECK.with(|current| *current.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CURRENT_CHECK.with(|current| current.borrow_mut().replace(check_id.to_owned())));
    f()
}

fn current_check() -> Option<String> {
    CURRENT_CHECK.with(|current| current.borrow().clone())
}

/// Records a host-side step of the current check when dropped.
pub struct Span {
    label: Option<String>,
    started: Instant,
}

/// Time a host-side step of the check running on this thread.
pub fn span(label: impl FnOnce() -> String) -> Span {
    Span {
        label: is_enabled().then(label),
        started: Instant::now(),
    }
}

impl Span {
    /// Discard the span without recording it.
    pub fn cancel(mut self) {
        self.label = None;
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(label) = self.label.take() else {
            return;
        };
        let elapsed = self.started.elapsed();
        if elapsed < NEGLIGIBLE {
            return;
        }
        let check = current_check();
        with_recorder(|recorder| recorder.record_span(check.as_deref(), &label, elapsed, BazelNotes::default()));
    }
}

/// Record one finished subprocess against the check running on this thread, or
/// against `fallback_check_id` when the caller is not inside [`with_check`].
pub fn record_subprocess(
    fallback_check_id: &str,
    command: &Command,
    elapsed: Duration,
    stderr: &[u8],
    outcome: SubprocessOutcome,
) {
    if !is_enabled() {
        return;
    }
    let label = outcome.decorate(subprocess_label(command));
    let notes = if label.starts_with("bazel") {
        BazelNotes::from_stderr(stderr)
    } else {
        BazelNotes::default()
    };
    let check = current_check().unwrap_or_else(|| fallback_check_id.to_owned());
    with_recorder(|recorder| recorder.record_span(Some(&check), &label, elapsed, notes));
}

/// Render the report, or `None` when recording is off.
pub fn render() -> Option<String> {
    if !is_enabled() {
        return None;
    }
    let recorder = RECORDER.get()?;
    let recorder = recorder.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Some(recorder.render(recorder.started.elapsed()))
}

/// How a recorded subprocess ended, when that is not the ordinary case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubprocessOutcome {
    Finished,
    /// Killed after exceeding its wall-clock limit.
    TimedOut,
    /// The process did not succeed.
    Failed {
        /// Exit code when the process exited. `None` if it was killed, died
        /// on a signal, or polling/draining failed before a status existed.
        exit_status: Option<i32>,
    },
}

impl SubprocessOutcome {
    /// Mark the label so the slowest commands (the ones that ran out of time
    /// or failed) are visibly distinct from ones that completed.
    fn decorate(self, label: String) -> String {
        match self {
            Self::Finished => label,
            Self::TimedOut => format!("{label} [timed out]"),
            Self::Failed {
                exit_status: Some(code),
            } => format!("{label} [failed, exit {code}]"),
            Self::Failed { exit_status: None } => format!("{label} [failed]"),
        }
    }
}

/// A short, stable name for a subprocess: `bazel build`, `npx oxfmt@0.55.0`,
/// `rustfmt`. Bazel is named with its subcommand because the subcommand, not
/// the launcher, is what distinguishes a build from a query.
fn subprocess_label(command: &Command) -> String {
    let program = Path::new(command.get_program())
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| command.get_program().to_string_lossy().into_owned());
    let first_plain_arg = || {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .find(|arg| !arg.starts_with('-'))
            .map(|arg| arg.into_owned())
    };
    if crate::external::environment::is_bazel_launcher(Path::new(command.get_program())) {
        return match first_plain_arg() {
            Some(subcommand) => format!("bazel {subcommand}"),
            None => "bazel".to_owned(),
        };
    }
    if program == "npx"
        && let Some(package) = first_plain_arg()
    {
        return format!("npx {package}");
    }
    program
}

/// What Bazel said about a command that its duration alone does not explain.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BazelNotes {
    /// The client waited for another command holding the server lock.
    waited_for_lock: bool,
    /// The command's options differed from the previous command's, so Bazel
    /// threw away its analysis cache and re-analysed.
    discarded_analysis_cache: bool,
}

impl BazelNotes {
    fn from_stderr(stderr: &[u8]) -> Self {
        let stderr = String::from_utf8_lossy(stderr);
        Self {
            waited_for_lock: stderr.contains("Another command"),
            discarded_analysis_cache: stderr.contains("discarding analysis cache"),
        }
    }
}

#[derive(Debug, Default)]
struct SpanTotal {
    count: usize,
    elapsed: Duration,
    waited_for_lock: usize,
    discarded_analysis_cache: usize,
}

/// Spans in first-recorded order, merged by label.
#[derive(Debug, Default)]
struct Spans(Vec<(String, SpanTotal)>);

impl Spans {
    fn record(&mut self, label: &str, elapsed: Duration, notes: BazelNotes) {
        let index = match self.0.iter().position(|(existing, _)| existing == label) {
            Some(index) => index,
            None => {
                self.0.push((label.to_owned(), SpanTotal::default()));
                self.0.len() - 1
            }
        };
        let total = &mut self.0[index].1;
        total.count += 1;
        total.elapsed += elapsed;
        total.waited_for_lock += usize::from(notes.waited_for_lock);
        total.discarded_analysis_cache += usize::from(notes.discarded_analysis_cache);
    }

    fn render(&self, out: &mut String) {
        for (label, span) in &self.0 {
            let count = if span.count > 1 {
                format!(" x{}", span.count)
            } else {
                String::new()
            };
            let mut notes = Vec::new();
            if span.waited_for_lock > 0 {
                notes.push(note(span, span.waited_for_lock, "waited for another Bazel command"));
            }
            if span.discarded_analysis_cache > 0 {
                notes.push(note(
                    span,
                    span.discarded_analysis_cache,
                    "discarded Bazel's analysis cache",
                ));
            }
            let notes = if notes.is_empty() {
                String::new()
            } else {
                format!("  [{}]", notes.join("; "))
            };
            out.push_str(&format!(
                "timings: {:>9}  {:>9}  {label}{count}{notes}\n",
                "",
                seconds(span.elapsed)
            ));
        }
    }
}

#[derive(Debug)]
struct PhaseTiming {
    name: String,
    /// `None` while the phase is still running.
    elapsed: Option<Duration>,
    spans: Spans,
}

#[derive(Debug, Default)]
struct CheckTiming {
    wall: Option<Duration>,
    files: Option<usize>,
    spans: Spans,
}

#[derive(Debug)]
struct Recorder {
    started: Instant,
    phases: Vec<PhaseTiming>,
    checks: BTreeMap<String, CheckTiming>,
    /// Steps recorded before the first phase or between phases.
    unscoped: Spans,
}

impl Recorder {
    fn new(started: Instant) -> Self {
        Self {
            started,
            phases: Vec::new(),
            checks: BTreeMap::new(),
            unscoped: Spans::default(),
        }
    }

    fn begin_phase(&mut self, name: &str) {
        self.phases.push(PhaseTiming {
            name: name.to_owned(),
            elapsed: None,
            spans: Spans::default(),
        });
    }

    fn end_phase(&mut self, elapsed: Duration) {
        if let Some(phase) = self.phases.iter_mut().rev().find(|phase| phase.elapsed.is_none()) {
            phase.elapsed = Some(elapsed);
        }
    }

    /// Record a step against `check`, or — for a step that belongs to no
    /// check — against the phase that is running.
    fn record_span(&mut self, check: Option<&str>, label: &str, elapsed: Duration, notes: BazelNotes) {
        let spans = match check {
            Some(check) => &mut self.checks.entry(check.to_owned()).or_default().spans,
            None => match self.phases.last_mut().filter(|phase| phase.elapsed.is_none()) {
                Some(phase) => &mut phase.spans,
                None => &mut self.unscoped,
            },
        };
        spans.record(label, elapsed, notes);
    }

    fn record_files(&mut self, check: &str, files: usize) {
        self.checks.entry(check.to_owned()).or_default().files = Some(files);
    }

    fn record_check(&mut self, check: &str, wall: Duration) {
        // A check that ran more than once (a fix pass, then its verify pass)
        // reports the sum, so the line still accounts for all of its time.
        let timing = self.checks.entry(check.to_owned()).or_default();
        timing.wall = Some(timing.wall.unwrap_or_default() + wall);
    }

    fn render(&self, total: Duration) -> String {
        let mut out = String::new();
        out.push_str(&format!("timings: {} total\n", seconds(total)));
        if !self.phases.is_empty() {
            out.push_str("timings: phases, in order\n");
            for phase in &self.phases {
                let elapsed = phase.elapsed.map(seconds).unwrap_or_else(|| "-".to_owned());
                out.push_str(&format!("timings: {elapsed:>9}  {}\n", phase.name));
                phase.spans.render(&mut out);
            }
        }
        if !self.unscoped.0.is_empty() {
            out.push_str(&format!("timings: {:>9}  {RUN_SCOPE}\n", "-"));
            self.unscoped.render(&mut out);
        }

        let mut checks: Vec<(&String, &CheckTiming)> = self.checks.iter().collect();
        // Slowest first; ties and spans-only entries keep a stable id order.
        checks.sort_by(|left, right| {
            right
                .1
                .wall
                .unwrap_or_default()
                .cmp(&left.1.wall.unwrap_or_default())
                .then_with(|| left.0.cmp(right.0))
        });
        if !checks.is_empty() {
            out.push_str("timings: checks, slowest first (they run concurrently, so these overlap)\n");
        }
        let mut negligible = 0usize;
        for (check, timing) in checks {
            if timing.spans.0.is_empty() && timing.wall.is_some_and(|wall| wall < NEGLIGIBLE) {
                negligible += 1;
                continue;
            }
            let wall = timing.wall.map(seconds).unwrap_or_else(|| "-".to_owned());
            let files = match timing.files {
                Some(1) => " (1 file)".to_owned(),
                Some(files) => format!(" ({files} files)"),
                None => String::new(),
            };
            out.push_str(&format!("timings: {wall:>9}  {check}{files}\n"));
            timing.spans.render(&mut out);
        }
        if negligible > 0 {
            let noun = if negligible == 1 { "check" } else { "checks" };
            out.push_str(&format!(
                "timings: {:>9}  {negligible} more {noun}, each under {}\n",
                "",
                seconds(NEGLIGIBLE)
            ));
        }
        out
    }
}

/// `waited for another Bazel command`, or `2 of 3 waited for …` when only some
/// of a merged span's subprocesses did.
fn note(span: &SpanTotal, affected: usize, what: &str) -> String {
    if span.count == 1 {
        what.to_owned()
    } else {
        format!("{affected} of {} {what}", span.count)
    }
}

fn seconds(duration: Duration) -> String {
    format!("{:.3}s", duration.as_secs_f64())
}

/// Wraps a [`ProgressReporter`] to record each check's file count and wall
/// clock from the lifecycle events the runner already emits. Every event is
/// forwarded unchanged, so wrapping never alters the progress UI.
pub struct TimingsReporter {
    inner: Arc<dyn ProgressReporter>,
}

impl TimingsReporter {
    pub fn new(inner: Arc<dyn ProgressReporter>) -> Self {
        Self { inner }
    }
}

impl ProgressReporter for TimingsReporter {
    fn register(&self, check_id: &str, total_files: usize) {
        with_recorder(|recorder| recorder.record_files(check_id, total_files));
        self.inner.register(check_id, total_files);
    }

    fn start(&self, check_id: &str) {
        self.inner.start(check_id);
    }

    fn start_fix(&self, check_id: &str, pass: u32) {
        self.inner.start_fix(check_id, pass);
    }

    fn record_progress(&self, check_id: &str, processed: usize) {
        self.inner.record_progress(check_id, processed);
    }

    fn note_active(&self, check_id: &str, label: &str) {
        self.inner.note_active(check_id, label);
    }

    fn finish(&self, check_id: &str, files_failed: usize, elapsed: Duration) {
        with_recorder(|recorder| recorder.record_check(check_id, elapsed));
        self.inner.finish(check_id, files_failed, elapsed);
    }

    fn stream_findings(&self, result: &CheckResult) {
        self.inner.stream_findings(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn env_values_follow_the_usual_truthiness_rules() {
        for on in ["1", "true", "yes"] {
            assert!(env_requests_timings(Some(on)), "{on}");
        }
        for off in [None, Some(""), Some("0"), Some("false"), Some("FALSE")] {
            assert!(!env_requests_timings(off), "{off:?}");
        }
    }

    #[test]
    fn subprocesses_are_named_by_what_they_do() {
        let mut bazel = Command::new("/opt/homebrew/bin/bazel");
        bazel.args(["--max_idle_secs=60", "build", "--color=no", "//a:b"]);
        assert_eq!(subprocess_label(&bazel), "bazel build");

        let mut bazelisk = Command::new("bazelisk");
        bazelisk.args(["query", "deps(//a:b)"]);
        assert_eq!(subprocess_label(&bazelisk), "bazel query");

        let mut npx = Command::new("/cache/node/bin/npx");
        npx.args(["--yes", "oxfmt@0.55.0", "--list-different", "a.md"]);
        assert_eq!(subprocess_label(&npx), "npx oxfmt@0.55.0");

        let mut rustfmt = Command::new("/out/bin/rustfmt");
        rustfmt.args(["--check", "a.rs"]);
        assert_eq!(subprocess_label(&rustfmt), "rustfmt");
    }

    #[test]
    fn bazel_notes_come_from_what_bazel_printed() {
        let waited = b"Another command (pid=1) is running. Waiting for it to complete on the server (server_pid=2)...";
        assert_eq!(
            BazelNotes::from_stderr(waited),
            BazelNotes {
                waited_for_lock: true,
                discarded_analysis_cache: false,
            }
        );
        let discarded =
            b"WARNING: Build options --foo have changed, discarding analysis cache (this can be expensive).";
        assert_eq!(
            BazelNotes::from_stderr(discarded),
            BazelNotes {
                waited_for_lock: false,
                discarded_analysis_cache: true,
            }
        );
        assert_eq!(BazelNotes::from_stderr(b"INFO: Build completed"), BazelNotes::default());
    }

    #[test]
    fn report_orders_checks_by_wall_clock_and_merges_repeated_spans() {
        let mut recorder = Recorder::new(Instant::now());
        recorder.begin_phase("resolve changeset and descriptions");
        // A step that belongs to no check is listed under the running phase.
        recorder.record_span(None, "jj diff", ms(40), BazelNotes::default());
        recorder.record_span(None, "jj diff", ms(50), BazelNotes::default());
        recorder.end_phase(ms(120));
        recorder.begin_phase("run checks");

        recorder.record_files("format/rust", 3);
        recorder.record_span(Some("format/rust"), "rustfmt", ms(20), BazelNotes::default());
        recorder.record_span(Some("format/rust"), "rustfmt", ms(30), BazelNotes::default());
        recorder.record_check("format/rust", ms(400));

        recorder.record_files("lint/rust", 1);
        recorder.record_span(
            Some("lint/rust"),
            "bazel build",
            ms(8_000),
            BazelNotes {
                waited_for_lock: true,
                discarded_analysis_cache: true,
            },
        );
        recorder.record_check("lint/rust", ms(8_500));
        recorder.end_phase(ms(9_000));

        let report = recorder.render(ms(9_500));
        let expected = "\
timings: 9.500s total
timings: phases, in order
timings:    0.120s  resolve changeset and descriptions
timings:               0.090s  jj diff x2
timings:    9.000s  run checks
timings: checks, slowest first (they run concurrently, so these overlap)
timings:    8.500s  lint/rust (1 file)
timings:               8.000s  bazel build  [waited for another Bazel command; discarded Bazel's analysis cache]
timings:    0.400s  format/rust (3 files)
timings:               0.050s  rustfmt x2
";
        assert_eq!(report, expected);
    }

    #[test]
    fn merged_spans_say_how_many_subprocesses_a_note_applies_to() {
        let mut recorder = Recorder::new(Instant::now());
        let waited = BazelNotes {
            waited_for_lock: true,
            discarded_analysis_cache: false,
        };
        recorder.record_span(Some("lint/rust"), "bazel query", ms(100), waited);
        recorder.record_span(Some("lint/rust"), "bazel query", ms(100), BazelNotes::default());
        let report = recorder.render(ms(200));
        assert!(
            report.contains("bazel query x2  [1 of 2 waited for another Bazel command]"),
            "{report}"
        );
    }

    #[test]
    fn a_check_that_ran_twice_reports_the_sum() {
        let mut recorder = Recorder::new(Instant::now());
        recorder.record_check("format/rust", ms(300));
        recorder.record_check("format/rust", ms(200));
        let report = recorder.render(ms(500));
        assert!(report.contains("   0.500s  format/rust\n"), "{report}");
    }

    #[test]
    fn checks_that_took_no_time_are_counted_not_listed() {
        let mut recorder = Recorder::new(Instant::now());
        recorder.record_check("lint/rust", ms(700));
        for quick in ["file/size", "todo-expiry", "repo-visibility"] {
            recorder.record_files(quick, 1);
            recorder.record_check(quick, ms(1));
        }
        // Under the threshold, but it started a subprocess worth seeing.
        recorder.record_span(Some("format/bazel"), "buildifier", ms(2), BazelNotes::default());
        recorder.record_check("format/bazel", ms(3));

        let report = recorder.render(ms(700));
        assert!(report.contains("0.700s  lint/rust\n"), "{report}");
        assert!(report.contains("0.003s  format/bazel\n"), "{report}");
        assert!(report.contains("0.002s  buildifier\n"), "{report}");
        assert!(report.contains("3 more checks, each under 0.005s\n"), "{report}");
        for quick in ["file/size", "todo-expiry", "repo-visibility"] {
            assert!(
                !report.contains(quick),
                "{quick} should be counted, not listed:\n{report}"
            );
        }
    }

    #[test]
    fn steps_outside_any_phase_still_appear() {
        let mut recorder = Recorder::new(Instant::now());
        recorder.record_span(None, "jj root", ms(90), BazelNotes::default());
        let report = recorder.render(ms(90));
        assert!(report.contains("timings:         -  (outside any phase)\n"), "{report}");
        assert!(report.contains("0.090s  jj root\n"), "{report}");
    }

    #[test]
    fn subprocesses_that_ran_out_of_time_are_marked() {
        assert_eq!(
            SubprocessOutcome::Finished.decorate("bazel build".into()),
            "bazel build"
        );
        assert_eq!(
            SubprocessOutcome::TimedOut.decorate("bazel build".into()),
            "bazel build [timed out]"
        );
        assert_eq!(
            SubprocessOutcome::Failed { exit_status: None }.decorate("rustfmt".into()),
            "rustfmt [failed]"
        );
        assert_eq!(
            SubprocessOutcome::Failed { exit_status: Some(2) }.decorate("rustfmt".into()),
            "rustfmt [failed, exit 2]"
        );
    }

    #[test]
    fn recording_is_inert_until_enabled() {
        // The global recorder is never enabled by the test binary, so every
        // entry point must be a no-op that still runs the wrapped work.
        assert!(!is_enabled());
        assert_eq!(with_check("format/rust", || 7), 7);
        drop(span(|| unreachable!("the label is not built while recording is off")));
        drop(phase("resolve change plan"));
        record_subprocess(
            "format/rust",
            &Command::new("rustfmt"),
            ms(1),
            b"",
            SubprocessOutcome::Finished,
        );
        assert_eq!(render(), None);
    }
}
