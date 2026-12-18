//! Select the lines of a test log that say which test failed and why.
//!
//! A test log's last lines are whatever the process printed last, which is
//! often output from a test that passed. This module finds the failing test
//! cases and their assertion or error lines wherever they are in the log, for
//! XCTest, Swift Testing and Rust's libtest.

use std::time::Duration;

use boss_github::RequiredCheckFailure;

use crate::failure_detail::clip;
use crate::transient::clean_buildkite_log;
use crate::{CiLogReader, CiProvider, tail_lines};

/// Heading of an excerpt that names failing test cases.
pub const FAILING_TESTS_HEADING: &str = "Failing test cases (selected from the full job log):";

const MAX_HEAD_CHARS: usize = 400;
const MAX_DETAIL_CHARS: usize = 240;
const MAX_XCTEST_DETAIL_LINES: usize = 4;
const MAX_RUST_DETAIL_LINES: usize = 10;
const MAX_PANIC_DETAIL_LINES: usize = 4;
/// Characters of failing-test lines in one brief excerpt, shared by its jobs.
const EXCERPT_FAILURE_CHARS: usize = 8_000;
const MIN_JOB_FAILURE_CHARS: usize = 2_000;
const EXCERPT_FAILURE_LINES: usize = 60;
const MAX_TARGET_LINES: usize = 8;
/// Trailing lines kept beside a job's failing tests, for errors that are not
/// test cases.
const CONTEXT_TAIL_LINES: usize = 20;
const CONTEXT_TAIL_CHARS: usize = 2_000;
const PLAIN_TAIL_CHARS: usize = 6_000;
/// Room kept for the "lines omitted" notice.
const BUILD_ERROR_CHARS: usize = 2_000;
const OMISSION_RESERVE: usize = 80;

struct Finding {
    /// Test name, or the line itself when no test is named.
    key: String,
    head: String,
    detail: Vec<String>,
    /// Only repeats that a test failed; dropped when its error is also found.
    verdict: bool,
    /// Enough on its own to say a test failed or the test process died.
    evidence: bool,
}

impl Finding {
    fn new(key: impl Into<String>, head: impl AsRef<str>) -> Self {
        Self {
            key: key.into(),
            head: shorten_path(head.as_ref().trim_end()),
            detail: Vec::new(),
            verdict: false,
            evidence: true,
        }
    }

    fn detail<'a>(mut self, lines: impl IntoIterator<Item = &'a str>) -> Self {
        self.detail = lines.into_iter().map(|l| shorten_path(l.trim_end())).collect();
        self
    }

    fn verdict(mut self) -> Self {
        self.verdict = true;
        self
    }
}

#[derive(Default)]
struct Scan {
    findings: Vec<Finding>,
    /// XCTest case that has started and not yet reported a result.
    running: Option<String>,
    xctest_summary: Option<String>,
    rust_summaries: Vec<String>,
}

impl Scan {
    fn flush_running(&mut self) {
        if let Some(name) = self.running.take() {
            let head = format!("Test Case '{name}' started but never finished (crash, hang, or truncated log)");
            self.findings.push(Finding::new(name, head));
        }
    }
}

/// Failing-test lines of a cleaned log, at most `max_lines` lines and
/// `max_chars` bytes. `None` when the log shows no failing test.
pub(crate) fn select_failing_tests(lines: &[&str], max_lines: usize, max_chars: usize) -> Option<String> {
    let lines: Vec<&str> = lines.iter().map(|line| strip_actions_prefix(line)).collect();
    let timed_out = lines.iter().any(|line| line.contains("-- Test timed out"));
    let scan = scan(&lines, timed_out);
    render(scan, max_lines, max_chars)
}

fn scan(lines: &[&str], timed_out: bool) -> Scan {
    let mut scan = Scan::default();
    let mut in_failures_list = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        i += 1;
        if in_failures_list {
            if line.starts_with("    ") && !trimmed.is_empty() && !trimmed.contains(' ') {
                let head = format!("failed test: {trimmed}");
                scan.findings.push(Finding::new(trimmed, head).verdict());
                continue;
            }
            in_failures_list = trimmed.is_empty();
        }
        if trimmed.starts_with("====================") {
            scan.flush_running();
        } else if let Some(name) = xctest_assertion(trimmed) {
            let detail = following(&lines[i..], MAX_XCTEST_DETAIL_LINES, ends_xctest_message);
            scan.findings.push(Finding::new(name, trimmed).detail(detail));
        } else if let Some((name, rest)) = xctest_case(trimmed) {
            if rest.starts_with(" started") {
                scan.running = Some(name.to_owned());
            } else if rest.starts_with(" passed") || rest.starts_with(" skipped") {
                scan.running = None;
            } else if rest.starts_with(" failed") {
                scan.running = None;
                scan.findings.push(Finding::new(name, trimmed).verdict());
            }
        } else if trimmed.starts_with("Test Suite 'All tests' passed")
            || trimmed.starts_with("Test Suite 'All tests' failed")
        {
            scan.running = None;
        } else if let Some(finding) = swift_testing(trimmed, &lines[i..]) {
            scan.findings.push(finding);
        } else if let Some(name) = rust_output_header(trimmed) {
            let len = lines[i..]
                .iter()
                .position(|l| ends_rust_section(l.trim()))
                .unwrap_or(lines.len() - i);
            let detail = rust_section_detail(&lines[i..i + len]);
            scan.findings.push(Finding::new(name, trimmed).detail(detail));
            i += len;
        } else if let Some(name) = trimmed
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            scan.findings.push(Finding::new(name, trimmed).verdict());
        } else if trimmed == "failures:" {
            in_failures_list = true;
        } else if trimmed.starts_with("test result: FAILED") {
            scan.rust_summaries.push(trimmed.to_owned());
        } else if trimmed.starts_with("Executed ")
            && trimmed.contains(" failure")
            && !trimmed.contains("with 0 failures")
        {
            scan.xctest_summary = Some(trimmed.to_owned());
        } else if is_crash(trimmed) || (timed_out && trimmed.contains(" has been running for over ")) {
            scan.findings.push(Finding::new(trimmed, trimmed));
        } else if trimmed.contains("panicked at") {
            let detail = following(&lines[i..], MAX_PANIC_DETAIL_LINES, ends_panic_message);
            let mut finding = Finding::new(trimmed, trimmed).detail(detail);
            finding.evidence = false;
            scan.findings.push(finding);
        }
    }
    scan.flush_running();
    scan
}

/// `-[Suite test]` from `File.swift:12: error: -[Suite test] : XCTAssert…`.
fn xctest_assertion(line: &str) -> Option<&str> {
    let start = line.find(": error: -[")? + ": error: ".len();
    let end = start + line[start..].find(']')?;
    Some(&line[start..=end])
}

/// Name and remainder of a `Test Case '-[Suite test]' …` line.
fn xctest_case(line: &str) -> Option<(&str, &str)> {
    let rest = &line[line.find("Test Case '")? + "Test Case '".len()..];
    rest.split_once('\'')
}

fn ends_xctest_message(line: &str) -> bool {
    line.starts_with("Test Case ")
        || line.starts_with("Test Suite ")
        || line.starts_with("====")
        || line.starts_with("CoreData:")
        || line.contains(": error: -[")
}

/// A Swift Testing issue or failed-test line.
fn swift_testing(line: &str, rest: &[&str]) -> Option<Finding> {
    let test = line.strip_prefix("✘ Test ")?;
    if test.starts_with("run ") {
        return None;
    }
    if let Some((name, _)) = test.split_once(" recorded ") {
        let detail = rest
            .iter()
            .take(MAX_XCTEST_DETAIL_LINES)
            .take_while(|l| l.trim_start().starts_with('↳'))
            .copied();
        return Some(Finding::new(name, line).detail(detail));
    }
    let (name, _) = test.split_once(" failed ")?;
    Some(Finding::new(name, line).verdict())
}

/// Test name from libtest's `---- name stdout ----` or `---- name stderr ----`.
fn rust_output_header(line: &str) -> Option<&str> {
    let (name, stream) = line.strip_prefix("---- ")?.strip_suffix(" ----")?.rsplit_once(' ')?;
    let name = name.trim();
    (!name.is_empty() && matches!(stream, "stdout" | "stderr")).then_some(name)
}

fn ends_rust_section(line: &str) -> bool {
    rust_output_header(line).is_some() || line == "failures:" || line.starts_with("====")
}

fn ends_panic_message(line: &str) -> bool {
    line.starts_with("note: run with")
        || line.starts_with("stack backtrace:")
        || line.starts_with("test ")
        || line.contains("panicked at")
        || ends_rust_section(line)
}

/// The panic message of one test's captured output, or its last lines when it
/// failed without panicking (for example by returning `Err`).
fn rust_section_detail<'a>(section: &[&'a str]) -> Vec<&'a str> {
    let non_blank = |l: &&str| !l.trim().is_empty();
    match section.iter().position(|l| l.contains("panicked at")) {
        Some(panic) => std::iter::once(section[panic])
            .chain(following(
                &section[panic + 1..],
                MAX_RUST_DETAIL_LINES,
                ends_panic_message,
            ))
            .collect(),
        None => {
            let lines: Vec<&str> = section.iter().copied().filter(non_blank).collect();
            lines[lines.len().saturating_sub(MAX_PANIC_DETAIL_LINES)..].to_vec()
        }
    }
}

/// Up to `max` non-blank lines, stopping before the first that `ends` accepts.
fn following<'a>(lines: &[&'a str], max: usize, ends: fn(&str) -> bool) -> Vec<&'a str> {
    lines
        .iter()
        .copied()
        .take_while(|l| !ends(l.trim()))
        .filter(|l| !l.trim().is_empty())
        .take(max)
        .collect()
}

fn is_crash(line: &str) -> bool {
    line.contains(": Fatal error")
        || line.starts_with("Fatal error:")
        || line.starts_with("fatal runtime error:")
        || line.contains("has overflowed its stack")
        || line.contains("*** Terminating app due to uncaught exception")
        || line.starts_with("-- Test timed out")
}

/// Drop the job, step and timestamp columns of `gh run view --log-failed`.
fn strip_actions_prefix(line: &str) -> &str {
    let mut columns = line.splitn(3, '\t');
    let (Some(_), Some(_), Some(rest)) = (columns.next(), columns.next(), columns.next()) else {
        return line;
    };
    match rest.split_once(' ') {
        Some((stamp, text)) if stamp.ends_with('Z') && stamp.contains('T') => text,
        _ => line,
    }
}

/// Make a sandbox or runfiles source path repository-relative, so the line
/// budget goes to the message.
fn shorten_path(line: &str) -> String {
    for marker in [".runfiles/_main/", "/execroot/_main/"] {
        if let Some(at) = line.find(marker) {
            let start = line[..at].rfind(' ').map_or(0, |space| space + 1);
            return format!("{}{}", &line[..start], &line[at + marker.len()..]);
        }
    }
    line.to_owned()
}

fn render(scan: Scan, max_lines: usize, max_chars: usize) -> Option<String> {
    let Scan {
        mut findings,
        xctest_summary,
        rust_summaries,
        ..
    } = scan;
    if !findings.iter().any(|f| f.evidence) {
        return None;
    }
    let explained: std::collections::HashSet<String> =
        findings.iter().filter(|f| !f.verdict).map(|f| f.key.clone()).collect();
    let mut seen = std::collections::HashSet::new();
    findings.retain(|f| {
        if f.verdict {
            !explained.contains(&f.key) && seen.insert((f.key.clone(), None))
        } else {
            seen.insert((f.head.clone(), Some(f.detail.clone())))
        }
    });

    let footer: Vec<String> = rust_summaries
        .into_iter()
        .take(3)
        .chain(xctest_summary)
        .map(|line| clip(&line, MAX_DETAIL_CHARS))
        .collect();
    let mut lines_left = max_lines.saturating_sub(footer.len() + 1);
    let mut chars_left = max_chars.saturating_sub(footer.iter().map(|l| l.len() + 1).sum::<usize>() + OMISSION_RESERVE);
    let mut take = |line: &str, cap: usize| -> Option<String> {
        let line = clip(line, cap);
        if lines_left == 0 || line.len() + 1 > chars_left {
            return None;
        }
        lines_left -= 1;
        chars_left -= line.len() + 1;
        Some(line)
    };

    // Name every failing test before spending budget on repeats and messages.
    let mut blocks: Vec<Vec<String>> = vec![Vec::new(); findings.len()];
    let mut named = std::collections::HashSet::new();
    let first: Vec<bool> = findings
        .iter()
        .map(|f| f.evidence && named.insert(f.key.as_str()))
        .collect();
    let mut omitted = 0;
    for pass in [true, false] {
        for (n, finding) in findings.iter().enumerate() {
            if first[n] == pass {
                match take(&finding.head, MAX_HEAD_CHARS) {
                    Some(head) => blocks[n].push(head),
                    None => omitted += 1,
                }
            }
        }
    }
    for (n, finding) in findings.iter().enumerate() {
        if blocks[n].is_empty() {
            continue;
        }
        for line in &finding.detail {
            let Some(line) = take(line, MAX_DETAIL_CHARS) else {
                break;
            };
            blocks[n].push(line);
        }
    }

    let mut out: Vec<String> = blocks.into_iter().flatten().collect();
    if omitted > 0 {
        out.push(format!("… ({omitted} more failing-test lines omitted)"));
    }
    out.extend(footer);
    Some(out.join("\n"))
}

fn bounded_tail(log: &str, lines: usize, bytes: usize) -> String {
    let spoken: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = tail_lines(&spoken.join("\n"), lines);
    let mut start = tail.len().saturating_sub(bytes);
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    tail[start..].to_owned()
}

/// Excerpt of the failing jobs' full logs for a CI-fix brief: each job's
/// failing test cases, plus a short tail for anything that is not a test.
///
/// `jobs` holds `(check name, raw log)`. When no log shows a failing test, the
/// result is [`crate::control_excerpt`] of the first log.
pub fn brief_log_excerpt(jobs: &[(String, String)]) -> String {
    let cleaned: Vec<(&str, String)> = jobs
        .iter()
        .take(crate::failure_detail::MAX_JOBS)
        .map(|(name, log)| (name.as_str(), clean_buildkite_log(log)))
        .filter(|(_, log)| !log.trim().is_empty())
        .collect();
    let with_tests = cleaned
        .iter()
        .filter(|(_, log)| {
            let lines: Vec<&str> = log.lines().collect();
            select_failing_tests(&lines, EXCERPT_FAILURE_LINES, MIN_JOB_FAILURE_CHARS).is_some()
        })
        .count();
    if with_tests == 0 {
        return cleaned
            .first()
            .map_or_else(String::new, |(_, log)| crate::control_excerpt(log));
    }
    let chars = (EXCERPT_FAILURE_CHARS / with_tests).max(MIN_JOB_FAILURE_CHARS);
    let mut out = format!("{FAILING_TESTS_HEADING}\n");
    for (name, log) in &cleaned {
        let lines: Vec<&str> = log.lines().collect();
        out.push_str(&format!("\n[{name}]\n"));
        match select_failing_tests(&lines, EXCERPT_FAILURE_LINES, chars) {
            Some(failing) => {
                let mut targets: Vec<&str> = lines
                    .iter()
                    .copied()
                    .filter(|line| crate::failure_detail::target_from_line(line).is_some())
                    .collect();
                targets.dedup();
                for target in targets.into_iter().take(MAX_TARGET_LINES) {
                    out.push_str(&clip(target.trim(), MAX_DETAIL_CHARS));
                    out.push('\n');
                }
                out.push_str(&failing);
                out.push_str(&format!("\n\nLast {CONTEXT_TAIL_LINES} lines of this job's log:\n"));
                out.push_str(&bounded_tail(log, CONTEXT_TAIL_LINES, CONTEXT_TAIL_CHARS));
                // A target that failed to build is not a failing test; its
                // diagnostic is rarely within the tail, so quote it separately.
                if let Some(errors) = crate::failure_detail::build_error_excerpt(log) {
                    out.push_str("\n\nTargets that failed to build:\n");
                    out.push_str(&clip(&errors, BUILD_ERROR_CHARS));
                }
            }
            None => {
                out.push_str("No failing test case found; end of this job's log:\n");
                out.push_str(&bounded_tail(log, crate::CONTROL_EXCERPT_LINES, PLAIN_TAIL_CHARS));
            }
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// Read the full logs of the failing jobs, at once, and build their
/// [`brief_log_excerpt`]. A job whose read fails or outlasts `deadline` is left
/// out; the result is empty when no log could be read.
pub async fn gather_brief_excerpt(
    failures: &[RequiredCheckFailure],
    make_reader: impl Fn(CiProvider, &str) -> Box<dyn CiLogReader>,
    deadline: Duration,
) -> String {
    let mut reads = tokio::task::JoinSet::new();
    let with_job = failures
        .iter()
        .filter_map(|f| f.provider_job_id.clone().map(|id| (f, id)));
    for (order, (failure, job_id)) in with_job.take(crate::failure_detail::MAX_JOBS).enumerate() {
        let reader = make_reader(failure.provider, &failure.target_url);
        let name = failure.name.clone();
        reads.spawn(async move {
            let log = tokio::time::timeout(deadline, reader.read_log_full(&job_id)).await;
            (order, name, log)
        });
    }
    let mut jobs = Vec::new();
    while let Some(read) = reads.join_next().await {
        match read {
            Ok((order, name, Ok(Ok(log)))) => jobs.push((order, (name, log))),
            Ok((_, name, failed)) => {
                tracing::debug!(check = %name, ?failed, "ci log excerpt: job log read failed");
            }
            Err(err) => tracing::debug!(?err, "ci log excerpt: job log read task failed"),
        }
    }
    jobs.sort_by_key(|(order, _)| *order);
    let jobs: Vec<(String, String)> = jobs.into_iter().map(|(_, job)| job).collect();
    brief_log_excerpt(&jobs)
}

#[cfg(test)]
#[path = "test_failures_tests.rs"]
mod tests;
