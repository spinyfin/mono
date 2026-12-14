//! The bounded log text the CI failure classifier reads for one job.
//!
//! The classifier reads the last [`LOG_TAIL_LINES`] lines of a job log. A
//! `--keep_going` Bazel build can print its per-action failures (for example
//! `Compiling Rust rlib //pkg:lib (Rustc) failed: (Exit 34): Multiple errors
//! during bulk transfer`) thousands of lines before the generic `ERROR: Build
//! did NOT complete successfully` summary. A plain tail then holds only that
//! summary, and the summary decides the verdict instead of the per-target
//! exit codes. [`classifier_log`] keeps the tail and puts every earlier Bazel
//! failure block in front of it, so the classifier sees each failed target's
//! own line wherever it was printed.
//!
//! Block bodies are capped at [`MAX_CARRIED_LINES`]. Lines that can veto or
//! decide the verdict ([`is_verdict_decisive_line`]) are always carried, and
//! the scan continues through the prefix after that budget is spent, so a
//! later compile error cannot be dropped because earlier `(Exit 34)` blocks
//! filled the cap (and the converse). Non-adjacent slices are joined with
//! [`OMISSION_MARKER`] so one action's host-infra scan cannot run into the
//! next slice.

use crate::tail_lines;
use crate::transient::{LOG_TAIL_LINES, ends_bazel_action_output, is_verdict_decisive_line};

/// Most block-body lines carried from before the tail. Decisive lines are
/// carried in addition to this budget.
const MAX_CARRIED_LINES: usize = 2_000;

/// Most non-decisive lines carried from one failure block: its header plus
/// the start of the action output Bazel prints under it. The rest of the
/// action is still scanned for [`is_verdict_decisive_line`] matches, so a
/// rustc diagnostic past this cap (the usual `--verbose_failures` command
/// dump) is not dropped.
const MAX_BLOCK_LINES: usize = 40;

/// Neutral Bazel-owned line inserted between non-adjacent carried slices so
/// the host-infra action scan stops at the splice instead of reading into
/// the next block or the tail.
const OMISSION_MARKER: &str = "INFO: [classifier_window] lines omitted";

/// Classifier input for a cleaned (see
/// [`crate::transient::clean_buildkite_log`]) full job log.
///
/// A log of at most [`LOG_TAIL_LINES`] lines is returned whole. A longer log
/// returns the failure blocks found before the last [`LOG_TAIL_LINES`] lines,
/// in log order, with block bodies capped at [`MAX_CARRIED_LINES`], followed
/// by those last lines. Decisive lines are always included; omitted gaps are
/// marked with [`OMISSION_MARKER`].
pub fn classifier_log(cleaned: &str) -> String {
    let lines: Vec<&str> = cleaned.lines().collect();
    if lines.len() <= LOG_TAIL_LINES {
        return tail_lines(cleaned, LOG_TAIL_LINES);
    }
    let tail_start = lines.len() - LOG_TAIL_LINES;
    let mut carried: Vec<&str> = Vec::new();
    let mut last_src: Option<usize> = None;
    let mut body_budget = MAX_CARRIED_LINES;
    let mut idx = 0;
    while idx < tail_start {
        let trimmed = lines[idx].trim();
        if is_failure_header(trimmed) {
            let action_end = action_end(&lines, idx, tail_start);
            let body_cap = action_end.min(idx + MAX_BLOCK_LINES);
            let mut j = idx;
            while j < body_cap && body_budget > 0 {
                push_carried(&mut carried, &mut last_src, j, lines[j]);
                body_budget -= 1;
                j += 1;
            }
            while j < action_end {
                if is_verdict_decisive_line(lines[j].trim()) {
                    push_carried(&mut carried, &mut last_src, j, lines[j]);
                }
                j += 1;
            }
            idx = action_end;
            continue;
        }
        if is_verdict_decisive_line(trimmed) {
            push_carried(&mut carried, &mut last_src, idx, lines[idx]);
        }
        idx += 1;
    }
    if last_src.is_some_and(|prev| tail_start > prev + 1) {
        carried.push(OMISSION_MARKER);
    }
    carried.extend_from_slice(&lines[tail_start..]);
    carried.join("\n")
}

fn push_carried<'a>(carried: &mut Vec<&'a str>, last_src: &mut Option<usize>, src_idx: usize, line: &'a str) {
    if last_src.is_some_and(|prev| src_idx > prev + 1) {
        carried.push(OMISSION_MARKER);
    }
    carried.push(line);
    *last_src = Some(src_idx);
}

/// A line that starts a Bazel (or Xcode) failure block: an `ERROR:` action
/// or target header, a failed or timed-out test target, a compiler /
/// checkleft `error[...]` diagnostic, or an Xcode `** TEST/BUILD FAILED **`
/// marker.
fn is_failure_header(trimmed: &str) -> bool {
    trimmed.starts_with("ERROR:")
        || trimmed.starts_with("FAIL: //")
        || trimmed.starts_with("TIMEOUT: //")
        || trimmed.starts_with("error[")
        || trimmed.contains("** TEST FAILED **")
        || trimmed.contains("** BUILD FAILED **")
}

/// End (exclusive) of the action starting at `start`: the next Bazel-owned
/// message (another header, an `INFO:` / `FAILED:` / `FAIL:` / `TIMEOUT:` /
/// `Target ` line, or a Bazel progress line) or `limit`.
fn action_end(lines: &[&str], start: usize, limit: usize) -> usize {
    (start + 1..limit)
        .find(|&n| starts_bazel_message(lines[n].trim()))
        .unwrap_or(limit)
}

fn starts_bazel_message(trimmed: &str) -> bool {
    is_failure_header(trimmed) || ends_bazel_action_output(trimmed) || is_bazel_progress_line(trimmed)
}

/// Bazel's numbered progress line (`[9,012 / 20,000] …`), not an arbitrary
/// `[` prefix.
fn is_bazel_progress_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    let Some((counts, _)) = rest.split_once(']') else {
        return false;
    };
    let mut parts = counts.split('/');
    let Some(left) = parts.next() else {
        return false;
    };
    let Some(right) = parts.next() else {
        return false;
    };
    parts.next().is_none() && is_bazel_progress_count(left.trim()) && is_bazel_progress_count(right.trim())
}

fn is_bazel_progress_count(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == ',')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transient::{JobEvidence, TransientSignal, Verdict, classify_job, clean_buildkite_log};

    fn failed_job(log: String) -> JobEvidence {
        JobEvidence {
            state: "failed".to_owned(),
            exit_status: Some(1),
            signal_reason: None,
            log_tail: Some(log),
        }
    }

    /// Progress output a `--keep_going` build keeps printing after its first
    /// failures, long enough to push them out of the trailing window.
    fn progress(lines: usize) -> String {
        (0..lines)
            .map(|n| format!("[{n} / 20,000] Compiling Rust rlib //pkg{n}:lib; 3s remote\n"))
            .collect()
    }

    /// The failed-target lines of the linux `bazel-build-test` job on mono
    /// build 34967 (mono#4686): every failed action ended in Bazel exit 34,
    /// and the job's last failure line was only the generic summary.
    const EXIT_34_ACTIONS: &str = "\
ERROR: /var/lib/buildkite-agent/builds/zoologist-2/spinyfin/mono/tools/boss/engine/driver/BUILD.bazel:5:13: Compiling Rust rlib //tools/boss/engine/driver:driver (Rustc) failed: (Exit 34): Multiple errors during bulk transfer: io.grpc.StatusRuntimeException: DEADLINE_EXCEEDED: CallOptions deadline exceeded after 59.999926149s. [closed=[], open=[[remote_addr=rbe.local/192.168.4.142:50051]]]
ERROR: /var/lib/buildkite-agent/builds/zoologist-2/spinyfin/mono/tools/boss/build-provenance/BUILD.bazel:20:10: Compiling Rust bin //tools/boss/build-provenance:build-provenance_test (Rustc) failed: (Exit 34): Multiple errors during bulk transfer: io.grpc.StatusRuntimeException: DEADLINE_EXCEEDED: CallOptions deadline exceeded after 59.999931207s.
ERROR: /var/lib/buildkite-agent/builds/zoologist-2/spinyfin/mono/tools/boss/build-provenance/BUILD.bazel:4:13: Compiling Rust rlib //tools/boss/build-provenance:build-provenance (RustcMetadata) failed: (Exit 34): Multiple errors during bulk transfer: io.grpc.StatusRuntimeException: DEADLINE_EXCEEDED: CallOptions deadline exceeded after 59.999902511s.
ERROR: /var/lib/buildkite-agent/builds/zoologist-2/spinyfin/mono/tools/boss/engine/driver/BUILD.bazel:40:10: Compiling Rust bin //tools/boss/engine/driver:driver_test (Rustc) failed: (Exit 34): Multiple errors during bulk transfer: Missing digest: 2e5308e375ddf1fc139c646e0826b73a92fcd65c9e5037e171f46dc622a3f8f8/4793476
";

    const SUMMARY: &str = "\
INFO: Elapsed time: 912.114s, Critical Path: 301.52s
INFO: 14211 processes: 9120 remote cache hit, 5091 remote.
ERROR: Build did NOT complete successfully
^^^ +++
[bazel-build] build/Clippy FAILED
";

    fn long_log(actions: &str) -> String {
        format!(
            "--- [bazel-build] building and checking Clippy\n{}{actions}{}{SUMMARY}",
            progress(200),
            progress(LOG_TAIL_LINES)
        )
    }

    #[test]
    fn exit_34_targets_before_the_tail_classify_the_job_as_infra() {
        let log = clean_buildkite_log(&long_log(EXIT_34_ACTIONS));

        // The trailing window alone holds only the generic summary.
        assert!(matches!(
            classify_job(&failed_job(tail_lines(&log, LOG_TAIL_LINES))),
            Verdict::Deterministic { .. }
        ));

        match classify_job(&failed_job(classifier_log(&log))) {
            Verdict::Transient { signal, evidence, .. } => {
                assert_eq!(signal, TransientSignal::BazelExit34);
                assert!(evidence.contains("//tools/boss/engine/driver:driver (Rustc) failed: (Exit 34)"));
            }
            other => panic!("expected infra bazel_exit_34, got {other:?}"),
        }
    }

    #[test]
    fn a_compile_error_before_the_tail_still_vetoes_exit_34() {
        let actions = format!(
            "{EXIT_34_ACTIONS}ERROR: /builds/mono/tools/boss/engine/core/BUILD.bazel:14:13: Compiling Rust rlib //tools/boss/engine/core:core (Rustc) failed: (Exit 1): process_wrapper failed\nerror[E0308]: mismatched types\n  --> tools/boss/engine/core/src/lib.rs:10:5\n"
        );
        let log = clean_buildkite_log(&long_log(&actions));
        match classify_job(&failed_job(classifier_log(&log))) {
            Verdict::Deterministic { evidence, .. } => {
                assert!(evidence.contains("//tools/boss/engine/core:core"), "{evidence}");
            }
            other => panic!("expected deterministic, got {other:?}"),
        }
    }

    #[test]
    fn short_logs_are_returned_whole() {
        let log = format!("{EXIT_34_ACTIONS}{SUMMARY}");
        assert_eq!(classifier_log(&log), log.trim_end_matches('\n'));
    }

    #[test]
    fn carried_blocks_stop_at_bazel_messages_and_are_bounded() {
        let mut early = String::new();
        for n in 0..(MAX_CARRIED_LINES * 2) {
            early.push_str(&format!(
                "ERROR: action {n} failed: (Exit 34)\ncause line {n}\nINFO: noise {n}\n"
            ));
        }
        let log = format!("{early}{}", progress(LOG_TAIL_LINES));
        let window = classifier_log(&log);
        let lines: Vec<&str> = window.lines().collect();
        assert!(
            lines.len() > MAX_CARRIED_LINES + LOG_TAIL_LINES,
            "decisive (Exit 34) headers after the body budget must still be carried"
        );
        assert_eq!(lines[0], "ERROR: action 0 failed: (Exit 34)");
        assert_eq!(lines[1], "cause line 0");
        assert_eq!(lines[2], OMISSION_MARKER);
        assert_eq!(lines[3], "ERROR: action 1 failed: (Exit 34)");
        assert!(!window.contains("INFO: noise"));
        assert!(window.contains(&format!(
            "ERROR: action {} failed: (Exit 34)",
            MAX_CARRIED_LINES * 2 - 1
        )));
        let cause_after_budget = window.lines().filter(|line| line.starts_with("cause line ")).count();
        assert_eq!(
            cause_after_budget,
            MAX_CARRIED_LINES / 2,
            "non-decisive block bodies still stop at the carried-line budget"
        );
    }

    #[test]
    fn compile_error_after_carried_line_cap_stays_deterministic() {
        let mut early = String::new();
        for n in 0..(MAX_CARRIED_LINES + 10) {
            early.push_str(&format!(
                "ERROR: /builds/mono/pkg{n}/BUILD.bazel:1:1: Compiling Rust rlib //pkg{n}:lib (Rustc) failed: (Exit 34)\ncause {n}\nINFO: done {n}\n"
            ));
        }
        early.push_str(
            "ERROR: /builds/mono/tools/boss/engine/core/BUILD.bazel:14:13: Compiling Rust rlib //tools/boss/engine/core:core (Rustc) failed: (Exit 1): process_wrapper failed\nerror[E0308]: mismatched types\n  --> tools/boss/engine/core/src/lib.rs:10:5\n",
        );
        let log = clean_buildkite_log(&format!("{early}{}", progress(LOG_TAIL_LINES)));
        match classify_job(&failed_job(classifier_log(&log))) {
            Verdict::Deterministic { evidence, .. } => {
                assert!(
                    evidence.contains("//tools/boss/engine/core:core") || evidence.contains("error[E0308]"),
                    "{evidence}"
                );
            }
            other => panic!("expected deterministic, got {other:?}"),
        }
    }

    #[test]
    fn exit_34_after_carried_line_cap_still_classifies_as_infra() {
        let mut early = String::new();
        for n in 0..(MAX_CARRIED_LINES + 10) {
            early.push_str(&format!("ERROR: unrelated filler {n}\ncause {n}\nINFO: x {n}\n"));
        }
        let log = clean_buildkite_log(&format!(
            "{early}{}{EXIT_34_ACTIONS}{}{SUMMARY}",
            progress(200),
            progress(LOG_TAIL_LINES)
        ));
        match classify_job(&failed_job(classifier_log(&log))) {
            Verdict::Transient { signal, evidence, .. } => {
                assert_eq!(signal, TransientSignal::BazelExit34);
                assert!(evidence.contains("(Exit 34)"), "{evidence}");
            }
            other => panic!("expected infra bazel_exit_34, got {other:?}"),
        }
    }

    #[test]
    fn splice_marker_keeps_clippy_exit_1_deterministic_when_tail_starts_with_disk_full() {
        let clippy = "\
ERROR: /builds/mono/tools/boss/BUILD.bazel:14:13: Clippy boss_engine failed: (Exit 1): process_wrapper failed
error[clippy::needless_return]: unused
";
        let tail = format!(
            "No space left on device\n{SUMMARY}{}",
            progress(LOG_TAIL_LINES.saturating_sub(6))
        );
        let log = clean_buildkite_log(&format!("{clippy}{}{tail}", progress(200)));
        let window = classifier_log(&log);
        assert!(
            window.contains(OMISSION_MARKER),
            "non-adjacent clippy block and tail must be separated: {window}"
        );
        match classify_job(&failed_job(window)) {
            Verdict::Deterministic { evidence, .. } => {
                assert!(
                    evidence.contains("Clippy boss_engine") || evidence.contains("(Exit 1)"),
                    "{evidence}"
                );
            }
            other => panic!("expected deterministic Clippy failure, got {other:?}"),
        }
    }

    #[test]
    fn xcode_test_failed_before_the_tail_is_carried() {
        let early = "** TEST FAILED **\nThe following tests failed:\n  FooTests.testBar\n";
        let log = clean_buildkite_log(&format!("{early}{}{SUMMARY}", progress(LOG_TAIL_LINES)));
        match classify_job(&failed_job(classifier_log(&log))) {
            Verdict::Deterministic { evidence, .. } => {
                assert!(evidence.contains("** TEST FAILED **"), "{evidence}");
            }
            other => panic!("expected deterministic, got {other:?}"),
        }
    }

    #[test]
    fn warning_does_not_end_the_block_before_a_disk_full_line() {
        let action = "\
ERROR: /builds/mono/tools/boss/BUILD.bazel:6:13: Compiling Rust rlib //tools/boss:lib (Rustc) failed: (Exit 1): process_wrapper failed
WARNING: stripping debug info
rustc-LLVM ERROR: IO error: No space left on device
";
        let log = clean_buildkite_log(&format!("{action}{}{SUMMARY}", progress(LOG_TAIL_LINES)));
        let window = classifier_log(&log);
        assert!(
            window.contains("No space left on device"),
            "WARNING: must not truncate the action before the disk-full line: {window}"
        );
        match classify_job(&failed_job(window)) {
            Verdict::Transient { signal, .. } => {
                assert_eq!(signal, TransientSignal::DiskFull);
            }
            other => panic!("expected disk_full, got {other:?}"),
        }
    }

    #[test]
    fn verbose_command_past_block_cap_still_carries_the_diagnostic() {
        let mut action = String::from(
            "ERROR: /builds/mono/tools/boss/engine/core/BUILD.bazel:14:13: Compiling Rust rlib //tools/boss/engine/core:core (Rustc) failed: (Exit 1): process_wrapper failed\n",
        );
        for n in 0..(MAX_BLOCK_LINES + 10) {
            action.push_str(&format!("    --extern dep{n}=/tmp/out/dep{n}.rlib \\\n"));
        }
        action.push_str("error[E0308]: mismatched types\n  --> tools/boss/engine/core/src/lib.rs:10:5\n");
        let log = clean_buildkite_log(&format!("{action}{}{SUMMARY}", progress(LOG_TAIL_LINES)));
        match classify_job(&failed_job(classifier_log(&log))) {
            Verdict::Deterministic { evidence, .. } => {
                assert!(
                    evidence.contains("error[E0308]") || evidence.contains("//tools/boss/engine/core:core"),
                    "{evidence}"
                );
            }
            other => panic!("expected deterministic, got {other:?}"),
        }
    }

    #[test]
    fn bracket_prefix_that_is_not_progress_does_not_end_the_block() {
        let action = "\
ERROR: /builds/mono/tools/boss/BUILD.bazel:6:13: Compiling Rust rlib //tools/boss:lib (Rustc) failed: (Exit 1): process_wrapper failed
[internal] rustc-LLVM ERROR: IO error: No space left on device
";
        let log = clean_buildkite_log(&format!("{action}{}{SUMMARY}", progress(LOG_TAIL_LINES)));
        let window = classifier_log(&log);
        assert!(
            window.contains("No space left on device"),
            "a non-progress [ prefix must stay inside the action: {window}"
        );
    }
}
