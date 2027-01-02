//! Transient-failure classification for a failed CI job, and the per-head
//! retry budget the engine's auto-retry sweep enforces.
//!
//! The engine retries a failed required check only on *positive* evidence
//! that the failure came from infrastructure rather than from the change.
//! Evidence is consulted in order of how structured it is:
//!
//! 1. Buildkite's own job record (`signal_reason`, `exit_status`, `state`):
//!    an agent that stopped or refused the job, or a job that never produced
//!    an exit status, is infrastructure by definition.
//! 2. A tool's distinct machine-readable outcome: checkleft exits `3` when
//!    it could not determine what changed or its GitHub call timed out, as
//!    opposed to `1` for a real finding (`tools/checkleft/README.md`, "Exit
//!    codes"). A failed PR-description lookup that answers HTTP 5xx is **not**
//!    yet a distinct outcome: checkleft reports it as an error finding with
//!    exit `1`, so that case is classified by step 3
//!    from the log text, not by exit status (see the `PR_DESCRIPTION_504_LOG`
//!    fixture).
//! 3. A conservative allowlist of upstream-unavailable log signatures (HTTP
//!    5xx from an API, gateway timeouts, connection resets, DNS failures),
//!    applied only when the same log carries no deterministic marker (a
//!    failing test target, a compiler error, a lint finding).
//!
//! Anything else is `Indeterminate` and is never retried: a deterministic
//! failure keeps flowing to the existing CI-fix revision path.
//!
//! The constants below are derived from measured mono pipeline history
//! (2026-10-06 → 2026-10-21, 2,323 builds): one positively transient PR
//! failure (an HTTP 504 resolving the PR description), two checkleft
//! input-unavailable exits on `main` builds, and no failure that needed
//! more than one retry to clear. The measurement table those limits
//! come from (including retry clear times per job) lands with #3242.

/// Maximum number of job retries the engine will request for one PR head
/// (`(work_item, head_sha)`), across all of its failing checks. Every
/// observed transient failure cleared on its first retry, and at most two
/// jobs on one build were ever retried together, so two is one full retry
/// per failing check with a 2x margin over the observed need. A head that
/// keeps failing transiently past this falls through to the existing
/// CI-fix revision path, where the failing check and reason are surfaced.
pub const TRANSIENT_RETRY_BUDGET_PER_HEAD: u32 = 2;

/// How many trailing log lines the engine reads for classification. A
/// failing `bazel-build-test` job uploads every test log as an artifact
/// after the failure, so its decisive `FAIL: //…` line sits 700–1,100 lines
/// before the end of the log in every sampled failure (five jobs, logs of
/// 1,159–1,683 lines); a window that misses it would call a real test
/// failure "indeterminate" instead of "deterministic". 5,000 lines covers
/// the longest sampled log three times over while still bounding the read.
pub const LOG_TAIL_LINES: usize = 5_000;

/// What the engine observed about one failed Buildkite job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobEvidence {
    /// Buildkite job `state` (`failed`, `timed_out`, `canceled`, …).
    pub state: String,
    /// Buildkite job `exit_status`; `None` when the job never reported one.
    pub exit_status: Option<i64>,
    /// Buildkite job `signal_reason` (`agent_stop`, `agent_refused`,
    /// `process_run_error`, `cancel`, …); `None` when the job exited on its own.
    pub signal_reason: Option<String>,
    /// Cleaned (no ANSI / Buildkite timestamp escapes) tail of the job log.
    pub log_tail: Option<String>,
}

/// The infrastructure class a transient verdict names. Stored verbatim
/// in `ci_failure_classifications.matched_signature` and rendered on the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientSignal {
    /// The Buildkite agent stopped, refused, expired, disconnected, or could not start the job.
    AgentLost,
    /// A Bazel action was killed by SIGKILL (raw signal 9 or shell status 137).
    ResourceKill,
    /// The check tool reported it could not gather its inputs (checkleft
    /// exit 3 with its PR-description-unavailable status line).
    CheckInputUnavailable,
    /// An upstream dependency (an API, a package mirror, DNS) was
    /// unreachable or answered 5xx.
    UpstreamUnavailable,
    /// Host disk filled up (`No space left on device` / `ENOSPC`).
    DiskFull,
    /// Bazel remote execution error (`Exit 34` / `REMOTE_ERROR`).
    BazelExit34,
    /// Bazel local environmental error (`Exit 36` / `LOCAL_ENVIRONMENTAL_ERROR`).
    BazelExit36,
    /// `java.io.IOException` originating in Bazel's disk, remote, or repository cache.
    CacheIoError,
    /// Bazel external repository / bzlmod extension or toolchain resolution corruption
    /// (e.g. `... has no package` on a canonical external/bzlmod repo).
    BazelExternalRepoCorrupt,
    /// Remote execution service unavailable (capabilities query or gRPC UNAVAILABLE).
    RemoteExecutionUnavailable,
}

impl TransientSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentLost => "agent_lost",
            Self::ResourceKill => "resource_kill",
            Self::CheckInputUnavailable => "check_input_unavailable",
            Self::UpstreamUnavailable => "upstream_unavailable",
            Self::DiskFull => "disk_full",
            Self::BazelExit34 => "bazel_exit_34",
            Self::BazelExit36 => "bazel_exit_36",
            Self::CacheIoError => "cache_io_error",
            Self::BazelExternalRepoCorrupt => "bazel_external_repo_corrupt",
            Self::RemoteExecutionUnavailable => "remote_execution_unavailable",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "agent_lost" => Some(Self::AgentLost),
            "resource_kill" => Some(Self::ResourceKill),
            "check_input_unavailable" => Some(Self::CheckInputUnavailable),
            "upstream_unavailable" => Some(Self::UpstreamUnavailable),
            "disk_full" => Some(Self::DiskFull),
            "bazel_exit_34" => Some(Self::BazelExit34),
            "bazel_exit_36" => Some(Self::BazelExit36),
            "cache_io_error" => Some(Self::CacheIoError),
            "bazel_external_repo_corrupt" => Some(Self::BazelExternalRepoCorrupt),
            "remote_execution_unavailable" => Some(Self::RemoteExecutionUnavailable),
            _ => None,
        }
    }
}

/// Classification of one failed job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Positive infrastructure evidence; safe to retry. `summary` is the
    /// short card label ("HTTP 504", "agent stopped"); `evidence` is the
    /// structured field or log line that proved it.
    Transient {
        signal: TransientSignal,
        summary: String,
        evidence: String,
    },
    /// The log carries a concrete failure marker; history may refine test failures.
    Deterministic { summary: String, evidence: String },
    /// A test failure contradicted by a same-commit passing target result. Never retried.
    Flaky { summary: String, evidence: String },
    /// No positive evidence either way. Never retried.
    Indeterminate { reason: String },
}

impl Verdict {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Transient { .. } => "transient",
            Self::Deterministic { .. } => "deterministic",
            Self::Flaky { .. } => "flaky",
            Self::Indeterminate { .. } => "indeterminate",
        }
    }

    /// Short human label for the card, whatever the verdict.
    pub fn summary(&self) -> &str {
        match self {
            Self::Transient { summary, .. } | Self::Deterministic { summary, .. } | Self::Flaky { summary, .. } => {
                summary
            }
            Self::Indeterminate { reason } => reason,
        }
    }

    /// The proving field / line, or the reason nothing could be proved.
    pub fn evidence(&self) -> &str {
        match self {
            Self::Transient { evidence, .. } | Self::Deterministic { evidence, .. } | Self::Flaky { evidence, .. } => {
                evidence
            }
            Self::Indeterminate { reason } => reason,
        }
    }
}

/// Buildkite `signal_reason` values that mean the agent, not the command,
/// ended the job. `cancel` is deliberately absent: a cancelled job is a
/// human or queue decision, not a transient fault.
const AGENT_SIGNAL_REASONS: &[(&str, &str)] = &[
    ("agent_stop", "agent stopped"),
    ("agent_refused", "agent refused the job"),
    ("process_run_error", "agent could not start the job"),
    ("agent_lost", "agent lost"),
    ("agent_disconnected", "agent disconnected"),
    ("expired", "job expired"),
];

pub(crate) fn is_agent_loss_signal(signal_reason: Option<&str>) -> bool {
    signal_reason.is_some_and(|reason| {
        AGENT_SIGNAL_REASONS
            .iter()
            .any(|(needle, _)| reason.eq_ignore_ascii_case(needle))
    })
}

/// Bazel exit code for `REMOTE_ERROR` (remote cache / remote execution
/// transport failure). Distinct from `LOCAL_ENVIRONMENTAL_ERROR` (36).
const BAZEL_REMOTE_ERROR_EXIT: i64 = 34;

/// Bazel exit code for `LOCAL_ENVIRONMENTAL_ERROR` (e.g. disk full, I/O error
/// on local cache or action output). Included in the structured infra table
/// after the change-defect veto, so a local environmental abort is retried
/// only when the log does not already prove a test or compile failure.
const BAZEL_LOCAL_ENVIRONMENTAL_EXIT: i64 = 36;

/// Exit code checkleft uses for "could not gather inputs" (its
/// `EXIT_CHANGESET_UNDETERMINED`).
const CHECKLEFT_INPUT_UNAVAILABLE_EXIT: i64 = 3;

/// Lines checkleft prints when its PR-description input could not be
/// resolved. Any one of them, together with exit status 3, is the tool's
/// own statement that it did not evaluate the change.
const CHECKLEFT_INPUT_UNAVAILABLE_LINES: &[&str] = &[
    "PR description surface: UNAVAILABLE",
    "GitHub API call timed out",
    "GitHub API PR description lookup",
];

/// Log markers that prove the change itself (a test failure, compiler error,
/// or Xcode build/test failure) is at fault. Any one of these vetoes every
/// infrastructure signature for the whole job.
const CONCRETE_CHANGE_DETERMINISTIC_MARKERS: &[(&str, &str)] = &[
    ("FAIL: //", "test target failed"),
    ("TIMEOUT: //", "test target timed out"),
    ("error[E", "compiler error"),
    ("** TEST FAILED **", "test failed"),
    ("** BUILD FAILED **", "build failed"),
];

/// Generic Bazel build/analysis terminators that appear both on real build
/// errors and as the trailing footer of a host-infrastructure crash (disk
/// full, Bazel exit 34, cache I/O exception, bzlmod repo corruption, remote
/// execution unavailable). These veto upstream-unavailable hints (preserving
/// existing download/fetch rules) but do NOT veto hard host-infrastructure
/// signatures.
const BAZEL_BUILD_TERMINATORS: &[(&str, &str)] = &[
    ("FAILED: Build did NOT complete", "build failed"),
    ("ERROR: Analysis of target", "build analysis failed"),
];

/// Concrete host/infrastructure signatures matched against the failing step's
/// cleaned output (never host name alone). Evaluated in order so more specific
/// root causes (`DiskFull`) take precedence over generic symptoms (`CacheIoError`
/// on the same `java.io.IOException ... (No space left on device)` line).
const DISK_FULL_SIGNATURES: &[(&str, &str)] = &[("No space left on device", "disk full"), ("ENOSPC", "disk full")];

const BAZEL_EXIT_34_SIGNATURES: &[(&str, &str)] = &[
    ("(Exit 34)", "Bazel exit 34"),
    ("exited with status 34", "Bazel exit 34"),
    ("Bazel exited with status 34", "Bazel exit 34"),
];

/// Substrings that anchor a `java.io.IOException` line to Bazel's disk,
/// remote, or repository cache rather than an arbitrary test exception or a
/// repository download error (`Error downloading [...]`).
const CACHE_IO_CONTEXT_NEEDLES: &[&str] = &[
    "disk_cache",
    "remote_cache",
    "Remote Cache",
    "repository_cache",
    "bazel_cache",
    "ActionCache",
    "DiskCacheClient",
    "RemoteCacheClient",
    "RemoteActionFileSystem",
];

const AGENT_LOG_SIGNATURES: &[(&str, &str)] = &[
    ("Agent lost", "agent lost"),
    ("agent lost", "agent lost"),
    ("The agent lost connection", "agent lost"),
    ("Agent disconnected", "agent disconnected"),
    ("agent disconnected", "agent disconnected"),
    ("Job expired", "job expired"),
    ("job expired", "job expired"),
    ("job has expired", "job expired"),
    ("The command exited with status -1", "agent lost"),
];

const REMOTE_EXEC_UNAVAILABLE_SIGNATURES: &[(&str, &str)] = &[
    (
        "Failed to query remote execution capabilities",
        "remote execution unavailable",
    ),
    ("Remote execution unavailable", "remote execution unavailable"),
    ("remote execution unavailable", "remote execution unavailable"),
    ("Cannot connect to remote execution", "remote execution unavailable"),
];

/// The loading-phase terminator. It proves the build failed, but a Bazel
/// repository fetch that dies on a retryable download also ends with it, so
/// it vetoes a transient verdict only when the log carries no retryable
/// download failure. Change-caused loading failures are still caught by
/// their own lines (`ERROR: Analysis of target`, permanent downloads, and
/// the in-repo loading defects recognised by [`is_loading_change_defect`]).
const LOADING_TERMINATOR: &str = "ERROR: Build did NOT complete successfully";

/// A loading-phase defect in the change's own packages: a missing in-repo
/// target or package, a visibility violation, or a diagnostic in an in-repo
/// `BUILD` / `BUILD.bazel` / `.bzl` file. These stay deterministic
/// even when the log also carries a retryable download failure, which would
/// otherwise exempt the bare [`LOADING_TERMINATOR`]. External-repo labels
/// (`@repo//...`) are excluded because a failed fetch surfaces as
/// `no such package '@repo//...'`.
fn is_loading_change_defect(line: &str) -> bool {
    let missing_in_repo = |needle: &str| {
        line.find(needle)
            .is_some_and(|i| !line[i + needle.len()..].starts_with("'@"))
    };
    missing_in_repo("no such target ")
        || missing_in_repo("no such package ")
        || line.contains(" is not visible from target ")
        || is_in_repo_build_file_error(line)
}

/// `ERROR: <abs path>/BUILD[.bazel]:<line>:<col>: ...` or the same for a
/// `.bzl` file: Bazel reporting a defect in a file the change can edit.
/// Repository-fetch and download diagnostics are excluded; those name the
/// file Bazel was fetching into, not an edit by the change.
fn is_in_repo_build_file_error(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("ERROR: ") else {
        return false;
    };
    if rest.starts_with("An error occurred during the fetch of repository")
        || rest.contains(DOWNLOAD_FAILURE_NEEDLE)
        || first_host_infra_signature(line).is_some()
    {
        return false;
    }
    let Some(path) = rest.split(':').next() else {
        return false;
    };
    if !path.starts_with('/') || path.contains("/external/") {
        return false;
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    file == "BUILD" || file == "BUILD.bazel" || file.ends_with(".bzl")
}

/// Whether `line` is a Bazel action-failure header naming an in-repo BUILD
/// declaration (`ERROR: /.../BUILD[.bazel]:...: ... failed ... (Exit ...)`).
fn is_in_repo_build_action_header(line: &str) -> bool {
    is_in_repo_build_file_error(line)
        && line
            .strip_prefix("ERROR: ")
            .is_some_and(|rest| rest.contains(" failed") && rest.contains("(Exit "))
}

/// Line prefixes that end one Bazel action's printed output and start
/// Bazel-owned output (another action, a summary, or a progress report).
/// Shared with the classifier window so a spliced log cannot let one
/// action's scan run into the next slice.
pub(crate) fn ends_bazel_action_output(trimmed: &str) -> bool {
    trimmed.starts_with("ERROR:")
        || trimmed.starts_with("INFO:")
        || trimmed.starts_with("FAILED:")
        || trimmed.starts_with("FAIL:")
        || trimmed.starts_with("TIMEOUT:")
        || trimmed.starts_with("Target ")
}

/// Whether `trimmed` can veto or decide [`classify_job`]'s verdict on its
/// own: a concrete change defect, or a host-infrastructure signature.
/// The classifier window always carries these, even after the block-body
/// budget is spent, so a later compile error cannot be crowded out by
/// earlier `(Exit 34)` blocks (and the converse).
pub(crate) fn is_verdict_decisive_line(trimmed: &str) -> bool {
    trimmed.starts_with("error:")
        || first_concrete_change_defect(trimmed).is_some()
        || first_host_infra_signature(trimmed).is_some()
}

/// Whether the output belonging to the action started at `header_idx` contains
/// a non-warning host infrastructure signature (for example `rustc-LLVM ERROR:
/// ... No space left on device`). Non-fatal `warning:`/`WARNING:` blocks (such
/// as a debug-strip ENOSPC warning) and signatures in other actions do not
/// qualify, so a real Clippy/rustc/genrule failure is not masked.
fn action_output_has_non_warning_host_infra(lines: &[&str], header_idx: usize) -> bool {
    let mut in_warning = false;
    for &raw_line in &lines[header_idx + 1..] {
        let trimmed = raw_line.trim();
        if ends_bazel_action_output(trimmed) {
            break;
        }
        if trimmed.starts_with("WARNING:") || trimmed.starts_with("warning:") {
            in_warning = true;
            continue;
        }
        if in_warning {
            let continuation = trimmed.is_empty()
                || raw_line.starts_with(' ')
                || raw_line.starts_with('\t')
                || trimmed.starts_with('|')
                || trimmed.starts_with('=')
                || trimmed.starts_with("-->");
            if continuation {
                continue;
            }
            in_warning = false;
        }
        if first_host_infra_signature(trimmed).is_some() {
            return true;
        }
    }
    false
}

/// Upstream-unavailable log signatures: `(needle, summary)`. Matched
/// case-sensitively against each log line; the summary is the card label.
const UPSTREAM_SIGNATURES: &[(&str, &str)] = &[
    ("HTTP 502", "HTTP 502"),
    ("HTTP 503", "HTTP 503"),
    ("HTTP 504", "HTTP 504"),
    ("502 Bad Gateway", "HTTP 502"),
    ("503 Service Unavailable", "HTTP 503"),
    ("504 Gateway Timeout", "HTTP 504"),
    ("Gateway Timeout", "gateway timeout"),
    ("GitHub API call timed out", "GitHub API timeout"),
    ("lookup transport error", "GitHub API unreachable"),
    ("connection reset by peer", "connection reset"),
    ("Connection reset by peer", "connection reset"),
    ("Could not resolve host", "DNS failure"),
    ("Temporary failure in name resolution", "DNS failure"),
    ("TLS handshake timeout", "TLS handshake timeout"),
];

/// Bazel prints `Error downloading [<url>] to <path>: <cause>` for every
/// failed fetch, permanent or not. It is evidence only together with a
/// retryable cause on the same line.
const DOWNLOAD_FAILURE_NEEDLE: &str = "Error downloading [";

/// Causes that make a failed download change-caused or permanent: a wrong
/// URL, missing credentials, or a pinned checksum that does not match.
const PERMANENT_DOWNLOAD_CAUSES: &[&str] = &[
    "returned 404",
    "404 Not Found",
    "Not Found",
    "returned 401",
    "returned 403",
    "Unauthorized",
    "Forbidden",
    "hecksum",
    "SHA-256",
    "sha256",
];

/// Causes that name an unreachable or overloaded server, with the card label.
const RETRYABLE_DOWNLOAD_CAUSES: &[(&str, &str)] = &[
    ("timed out", "dependency download timed out"),
    ("Timeout", "dependency download timed out"),
    ("onnection reset", "dependency download connection reset"),
    ("returned 500", "dependency download HTTP 500"),
    ("returned 502", "dependency download HTTP 502"),
    ("returned 503", "dependency download HTTP 503"),
    ("returned 504", "dependency download HTTP 504"),
    ("500 Internal Server Error", "dependency download HTTP 500"),
    ("Service Unavailable", "dependency download HTTP 503"),
    ("Bad Gateway", "dependency download HTTP 502"),
];

/// Match the action failure itself, never an exit number in arbitrary output.
fn is_resource_kill(line: &str) -> bool {
    line.starts_with("ERROR: ")
        && line.contains(" failed: ")
        && [
            "(Exit 9): process_wrapper failed:",
            "(Exit 137): process_wrapper failed:",
        ]
        .iter()
        .any(|needle| line.contains(needle))
}

/// Runtime options controlling optional classification rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassifyOptions {
    /// Recognise `[ci-env] error: the remote executor at <host> port <port> did
    /// not accept a connection within <n>s after a <n>s retry window` as
    /// `TransientSignal::RemoteExecutionUnavailable`.
    pub ci_env_remote_executor_connect_failure: bool,
}

impl Default for ClassifyOptions {
    fn default() -> Self {
        Self {
            ci_env_remote_executor_connect_failure: true,
        }
    }
}

/// Classify one failed job from its structured record and cleaned log tail.
pub fn classify_job(evidence: &JobEvidence) -> Verdict {
    classify_job_with_options(evidence, ClassifyOptions::default())
}

/// Classify one failed job using explicit runtime classification options.
pub fn classify_job_with_options(evidence: &JobEvidence, options: ClassifyOptions) -> Verdict {
    // 1. Structured Buildkite signals (never host name alone).
    if let Some(reason) = evidence.signal_reason.as_deref()
        && let Some((_, summary)) = AGENT_SIGNAL_REASONS.iter().find(|(r, _)| *r == reason)
    {
        return Verdict::Transient {
            signal: TransientSignal::AgentLost,
            summary: (*summary).to_owned(),
            evidence: format!("buildkite job signal_reason={reason}"),
        };
    }
    if evidence.state == "expired" {
        return Verdict::Transient {
            signal: TransientSignal::AgentLost,
            summary: "job expired".to_owned(),
            evidence: "buildkite job state=expired".to_owned(),
        };
    }
    if evidence.state == "failed" && evidence.exit_status == Some(-1) {
        return Verdict::Transient {
            signal: TransientSignal::AgentLost,
            summary: "agent lost".to_owned(),
            evidence: "buildkite job failed with exit_status=-1 (no exit status: agent lost)".to_owned(),
        };
    }
    // 2. Concrete change-defect markers veto every log-based and structured
    //    exit-code infra shortcut. A job that exits 34/36 while its log shows
    //    a real test or compile failure is a change defect, not host infra.
    if let Some(log) = evidence.log_tail.as_deref()
        && let Some((line, summary)) = first_concrete_change_defect(log)
    {
        return Verdict::Deterministic {
            summary: summary.to_owned(),
            evidence: line,
        };
    }

    if evidence.state == "failed"
        && matches!(
            evidence.exit_status,
            Some(BAZEL_REMOTE_ERROR_EXIT | BAZEL_LOCAL_ENVIRONMENTAL_EXIT)
        )
    {
        let line_evidence = evidence
            .log_tail
            .as_deref()
            .and_then(|log| first_host_infra_signature_with_options(log, options));
        if let Some((signal, summary, line)) = line_evidence {
            return Verdict::Transient {
                signal,
                summary: summary.to_owned(),
                evidence: line,
            };
        }
        let exit = evidence.exit_status.unwrap_or(0);
        if exit == BAZEL_REMOTE_ERROR_EXIT {
            return Verdict::Transient {
                signal: TransientSignal::BazelExit34,
                summary: "Bazel exit 34".to_owned(),
                evidence: "buildkite job failed with exit_status=34 (Bazel remote error)".to_owned(),
            };
        }
        return Verdict::Transient {
            signal: TransientSignal::BazelExit36,
            summary: "Bazel exit 36".to_owned(),
            evidence: "buildkite job failed with exit_status=36 (Bazel local environmental error)".to_owned(),
        };
    }

    let Some(log) = evidence.log_tail.as_deref() else {
        return Verdict::Indeterminate {
            reason: format!(
                "no log available (state={}, exit_status={})",
                evidence.state,
                exit_label(evidence.exit_status)
            ),
        };
    };

    // 3. Hard host/infrastructure signatures in step output. These naturally
    //    produce generic Bazel build-aborted footers (`FAILED: Build did NOT
    //    complete`, `ERROR: Analysis of target`), so they run before the
    //    generic terminator check below.
    if let Some((signal, summary, line)) = first_host_infra_signature_with_options(log, options) {
        return Verdict::Transient {
            signal,
            summary: summary.to_owned(),
            evidence: line,
        };
    }

    // 4. Generic Bazel build/analysis terminators veto upstream hints.
    if let Some((line, summary)) = first_bazel_build_terminator(log) {
        return Verdict::Deterministic {
            summary: summary.to_owned(),
            evidence: line,
        };
    }

    // 5. The tool's own machine-readable "input unavailable" outcome.
    if evidence.exit_status == Some(CHECKLEFT_INPUT_UNAVAILABLE_EXIT)
        && let Some(line) = first_line_containing(log, CHECKLEFT_INPUT_UNAVAILABLE_LINES)
    {
        return Verdict::Transient {
            signal: TransientSignal::CheckInputUnavailable,
            summary: upstream_summary(&line).unwrap_or("check input unavailable").to_owned(),
            evidence: format!("exit status 3 (input undetermined): {line}"),
        };
    }

    // 6. Upstream-unavailable signatures.
    for line in log.lines() {
        if let Some(summary) = upstream_summary(line) {
            return Verdict::Transient {
                signal: TransientSignal::UpstreamUnavailable,
                summary: summary.to_owned(),
                evidence: truncate(line.trim(), 300),
            };
        }
    }

    Verdict::Indeterminate {
        reason: format!(
            "no transient evidence (state={}, exit_status={})",
            evidence.state,
            exit_label(evidence.exit_status)
        ),
    }
}

fn exit_label(exit: Option<i64>) -> String {
    exit.map(|e| e.to_string()).unwrap_or_else(|| "none".to_owned())
}

fn upstream_summary(line: &str) -> Option<&'static str> {
    UPSTREAM_SIGNATURES
        .iter()
        .find(|(needle, _)| line.contains(needle))
        .map(|(_, summary)| *summary)
        .or_else(|| download_failure_summary(line))
}

/// A failed Bazel download is transient only when the same line names a
/// retryable cause and no permanent one.
fn download_failure_summary(line: &str) -> Option<&'static str> {
    if !line.contains(DOWNLOAD_FAILURE_NEEDLE) {
        return None;
    }
    let cause = download_cause(line);
    if PERMANENT_DOWNLOAD_CAUSES.iter().any(|p| cause.contains(p)) {
        return None;
    }
    RETRYABLE_DOWNLOAD_CAUSES
        .iter()
        .find(|(needle, _)| cause.contains(needle))
        .map(|(_, summary)| *summary)
}

/// The text after the URL on a download-failure line. The URL itself may
/// contain "404" or "403"; only the cause is judged.
fn download_cause(line: &str) -> &str {
    line.split_once(']').map_or(line, |(_, rest)| rest)
}

/// Whether `line` is a failed download whose cause is permanent (wrong URL,
/// missing credentials, checksum mismatch).
fn is_permanent_download_failure(line: &str) -> bool {
    if !line.contains(DOWNLOAD_FAILURE_NEEDLE) {
        return false;
    }
    let cause = download_cause(line);
    PERMANENT_DOWNLOAD_CAUSES.iter().any(|p| cause.contains(p))
}

fn first_line_containing(log: &str, needles: &[&str]) -> Option<String> {
    log.lines()
        .find(|line| needles.iter().any(|n| line.contains(n)))
        .map(|line| truncate(line.trim(), 300))
}

/// First log line proving the change itself (not infrastructure) failed.
/// Does NOT include Bazel's generic build-aborted footers (`FAILED: Build did
/// NOT complete`, `ERROR: Analysis of target`, `LOADING_TERMINATOR`), because
/// those also follow host-infrastructure failures (disk full, exit 34, cache
/// I/O errors, bzlmod external repo corruption, remote execution unavailable).
fn first_concrete_change_defect(log: &str) -> Option<(String, &'static str)> {
    let resource_kill = log.lines().any(|line| is_resource_kill(line.trim()));
    let lines: Vec<&str> = log.lines().collect();
    for (idx, raw_line) in lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        if is_loading_change_defect(trimmed) {
            if is_in_repo_build_action_header(trimmed) && action_output_has_non_warning_host_infra(&lines, idx) {
                continue;
            }
            return Some((
                truncate(trimmed, 300),
                if is_in_repo_build_action_header(trimmed) {
                    "build action failed"
                } else {
                    "build loading failed"
                },
            ));
        }
        if let Some((_, summary)) = CONCRETE_CHANGE_DETERMINISTIC_MARKERS
            .iter()
            .find(|(m, _)| trimmed.contains(m))
        {
            return Some((truncate(trimmed, 300), summary));
        }
        if resource_kill && trimmed.starts_with("error:") {
            return Some((truncate(trimmed, 300), "compiler error"));
        }
        if is_check_finding_line(trimmed) {
            return Some((truncate(trimmed, 300), "check finding"));
        }
        // A pin, checksum or auth defect is the change's fault; it vetoes
        // any transient evidence elsewhere in the log or on the same line.
        if is_permanent_download_failure(trimmed) {
            return Some((truncate(trimmed, 300), "dependency download failed permanently"));
        }
    }
    None
}

/// First generic Bazel build/analysis failure terminator in `log`.
fn first_bazel_build_terminator(log: &str) -> Option<(String, &'static str)> {
    let retryable_download = log.lines().any(|l| download_failure_summary(l).is_some());
    for line in log.lines() {
        let trimmed = line.trim();
        if !retryable_download && trimmed.contains(LOADING_TERMINATOR) {
            return Some((truncate(trimmed, 300), "build failed"));
        }
        if let Some((_, summary)) = BAZEL_BUILD_TERMINATORS.iter().find(|(m, _)| trimmed.contains(m)) {
            return Some((truncate(trimmed, 300), summary));
        }
    }
    None
}

/// Match concrete host/infrastructure failure signatures in step output.
/// Order matters: more specific root causes (`DiskFull`) win over secondary
/// symptoms (`CacheIoError` or `BazelExit34`) in the same log. Never matches
/// on host name alone.
fn first_host_infra_signature(log: &str) -> Option<(TransientSignal, &'static str, String)> {
    // Line-oriented helpers lack the job boundary needed by the CI setup rule.
    first_host_infra_signature_with_options(
        log,
        ClassifyOptions {
            ci_env_remote_executor_connect_failure: false,
        },
    )
}

fn first_host_infra_signature_with_options(
    log: &str,
    options: ClassifyOptions,
) -> Option<(TransientSignal, &'static str, String)> {
    // Pass 1: disk full / ENOSPC (highest specificity — e.g. a `java.io.IOException`
    // in disk_cache with `(No space left on device)` reports `"disk full"`).
    for line in log.lines() {
        let trimmed = line.trim();
        if let Some((_, summary)) = DISK_FULL_SIGNATURES.iter().find(|(needle, _)| trimmed.contains(needle)) {
            return Some((TransientSignal::DiskFull, summary, truncate(trimmed, 300)));
        }
    }
    // Pass 2: Buildkite agent/job lifecycle failures printed in logs.
    for line in log.lines() {
        let trimmed = line.trim();
        if let Some((_, summary)) = AGENT_LOG_SIGNATURES.iter().find(|(needle, _)| trimmed.contains(needle)) {
            return Some((TransientSignal::AgentLost, summary, truncate(trimmed, 300)));
        }
    }
    // Pass 3: Bazel exit 34 (`LOCAL_ENVIRONMENTAL_ERROR` or action `(Exit 34)`).
    for line in log.lines() {
        let trimmed = line.trim();
        if let Some((_, summary)) = BAZEL_EXIT_34_SIGNATURES
            .iter()
            .find(|(needle, _)| trimmed.contains(needle))
        {
            return Some((TransientSignal::BazelExit34, summary, truncate(trimmed, 300)));
        }
    }
    // Pass 4: `java.io.IOException` anchored to Bazel's disk/remote/repo cache
    // (excluding `Error downloading [...]`, which is handled separately by the
    // permanent-vs-retryable download rules).
    for line in log.lines() {
        let trimmed = line.trim();
        if trimmed.contains("java.io.IOException")
            && !trimmed.contains(DOWNLOAD_FAILURE_NEEDLE)
            && CACHE_IO_CONTEXT_NEEDLES.iter().any(|needle| trimmed.contains(needle))
        {
            return Some((
                TransientSignal::CacheIoError,
                "Bazel cache I/O error",
                truncate(trimmed, 300),
            ));
        }
    }
    // Pass 5: Bazel external repo / bzlmod extension or toolchain resolution corruption.
    for line in log.lines() {
        let trimmed = line.trim();
        if let Some(summary) = external_repo_corruption_summary(trimmed) {
            return Some((
                TransientSignal::BazelExternalRepoCorrupt,
                summary,
                truncate(trimmed, 300),
            ));
        }
    }
    // Pass 6: Remote execution unavailable (ignoring non-fatal `WARNING:` lines).
    let terminal_error = log
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with("🚨 Error: The command exited with status "))
        .filter(|line| !line.is_empty() && *line != "^^^ +++")
        .last();
    for line in log.lines() {
        let trimmed = line.trim();
        if let Some(summary) = remote_execution_unavailable_summary_with_options(
            trimmed,
            options.ci_env_remote_executor_connect_failure && terminal_error == Some(trimmed),
        ) {
            return Some((
                TransientSignal::RemoteExecutionUnavailable,
                summary,
                truncate(trimmed, 300),
            ));
        }
    }
    for line in log.lines() {
        if is_resource_kill(line.trim()) {
            return Some((
                TransientSignal::ResourceKill,
                "Bazel action killed (SIGKILL)",
                truncate(line.trim(), 300),
            ));
        }
    }
    None
}

/// Match Bazel bzlmod / external-repo or toolchain-resolution corruption lines
/// (e.g. `... has no package` for a canonical bzlmod extension repo like
/// `@@rules_rust++...`). In-repo packages (`//tools/...`) never match.
fn external_repo_corruption_summary(line: &str) -> Option<&'static str> {
    let references_external_bzlmod = line.contains("@@")
        || line.contains("+//")
        || line.contains("+'")
        || line.contains("~//")
        || line.contains("~'")
        || line.contains("/external/");
    if line.contains(" has no package") && references_external_bzlmod {
        return Some("external repo corruption");
    }
    if (line.contains("Toolchain resolution") || line.contains("toolchain resolution"))
        && (line.contains("corrupt") || line.contains("IOException") || line.contains("has no package"))
        && references_external_bzlmod
    {
        return Some("toolchain resolution corruption");
    }
    None
}

/// Match fatal remote-execution unavailability (excluding non-fatal `WARNING:`
/// cache lines that Bazel continues past).
fn remote_execution_unavailable_summary_with_options(
    line: &str,
    allow_ci_env_connect_timeout: bool,
) -> Option<&'static str> {
    if line.starts_with("WARNING:") {
        return None;
    }
    if allow_ci_env_connect_timeout && is_ci_env_remote_executor_connect_timeout(line) {
        return Some("remote execution unavailable");
    }
    if let Some((_, summary)) = REMOTE_EXEC_UNAVAILABLE_SIGNATURES
        .iter()
        .find(|(needle, _)| line.contains(needle))
    {
        return Some(summary);
    }
    let has_unavailable = line.contains("UNAVAILABLE") || line.contains("Unavailable");
    let has_remote_exec_context = line.contains("remote execution")
        || line.contains("Remote Execution")
        || line.contains("RemoteExecution")
        || line.contains("StatusRuntimeException")
        || line.contains("gRPC")
        || line.contains("grpc");
    if has_unavailable && has_remote_exec_context {
        return Some("remote execution unavailable");
    }
    None
}

/// Identify stored remote-execution evidence attributable only to the CI setup
/// connection rule. Excerpts can contain context around the matched line; an
/// independent remote-execution signature must remain valid with the rule off.
pub fn is_ci_env_remote_executor_connect_failure_evidence(excerpt: &str) -> bool {
    excerpt
        .lines()
        .any(|line| is_ci_env_remote_executor_connect_timeout(line.trim()))
        && !excerpt
            .lines()
            .any(|line| remote_execution_unavailable_summary_with_options(line.trim(), false).is_some())
}

/// Match the CI setup script's terminal error when the remote executor did not
/// accept a connection before the retry window expired:
/// `[ci-env] error: the remote executor at <host> port <port> did not accept a connection within <n>s after a <n>s retry window`
///
/// The transient `retrying in ...` lines emitted while polling are
/// deliberately ignored so a job that eventually connects and then fails on
/// real code is never classified as infrastructure.
fn is_ci_env_remote_executor_connect_timeout(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("[ci-env] error: the remote executor at ") else {
        return false;
    };
    let Some((host, rest)) = rest.split_once(" port ") else {
        return false;
    };
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((port, rest)) = rest.split_once(" did not accept a connection within ") else {
        return false;
    };
    if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some((connect_secs, rest)) = rest.split_once("s after a ") else {
        return false;
    };
    if connect_secs.is_empty() || !connect_secs.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some(window_secs) = rest.strip_suffix("s retry window") else {
        return false;
    };
    !window_secs.is_empty() && window_secs.chars().all(|c| c.is_ascii_digit())
}

/// `error[<check-id>]: <message>` from checkleft's human output, excluding
/// the "PR description could not be resolved; refusing to report clean"
/// refusal (which is not a finding about the change).
fn is_check_finding_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("error[") else {
        return false;
    };
    let Some((id, message)) = rest.split_once("]: ") else {
        return false;
    };
    // `error[E0308]`-style rustc codes are covered by DETERMINISTIC_MARKERS;
    // a checkleft id always contains a `/` (`boss-ism/pr-text-leakage`).
    id.contains('/') && !message.contains("could not be resolved")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Strip Buildkite's per-line timestamp escapes (`ESC _bk;t=<ms> BEL`),
/// ANSI SGR colour sequences, and carriage returns from a raw `bk job log`
/// body so the signature matching above sees plain text.
pub fn clean_buildkite_log(raw: &str) -> String {
    struct Strip {
        out: String,
    }
    impl anstyle_parse::Perform for Strip {
        fn print(&mut self, c: char) {
            if c != '\r' {
                self.out.push(c);
            }
        }
        fn execute(&mut self, byte: u8) {
            if byte != b'\r' && byte != 0x1b {
                self.out.push(byte as char);
            }
        }
    }
    let mut strip = Strip {
        out: String::with_capacity(raw.len()),
    };
    let mut parser = anstyle_parse::Parser::<anstyle_parse::DefaultCharAccumulator>::new();
    for byte in boss_engine_utils::ansi::ansi_bytes_with_apc_as_osc(raw) {
        parser.advance(&mut strip, byte);
    }
    strip.out
}

/// Whether one more retry fits the per-head budget.
pub fn retry_allowed(retries_used: u32, additional: u32, budget: u32) -> bool {
    retries_used.saturating_add(additional) <= budget
}

/// Whether a non-transient failing job is ambiguous enough to ask the
/// background coordinator (`ci_bg_coordinator_judgement`) before spending a
/// CI-fix attempt.
///
/// Returns `true` when the job matched no deterministic infrastructure
/// signature (`!matches!(verdict, Verdict::Transient { .. })`), was not
/// explicitly cancelled, and its log contains no unambiguous change-caused
/// defect (compiler error, non-timeout test failure, Xcode build/test failure,
/// checkleft finding, in-repo BUILD/visibility error, or permanent download
/// error). Covers timeouts (`TIMEOUT: //`, `state == "timed_out"`), flaky
/// network errors outside the deterministic allowlist, crashes in tooling, and
/// missing/truncated logs.
pub fn is_ambiguous_for_coordinator(evidence: &JobEvidence, verdict: &Verdict) -> bool {
    if matches!(verdict, Verdict::Transient { .. }) {
        return false;
    }
    if evidence.state == "canceled" || evidence.signal_reason.as_deref() == Some("cancel") {
        return false;
    }
    if let Some(log) = evidence.log_tail.as_deref()
        && has_unambiguous_code_defect(log)
    {
        return false;
    }
    true
}

fn has_unambiguous_code_defect(log: &str) -> bool {
    has_non_test_code_defect(log)
        || log
            .lines()
            .any(|line| line.contains("FAIL: //") || line.contains("** TEST FAILED **"))
}

pub(crate) fn has_non_test_code_defect(log: &str) -> bool {
    log.lines().any(|line| {
        let trimmed = line.trim();
        is_loading_change_defect(trimmed)
            || is_check_finding_line(trimmed)
            || is_permanent_download_failure(trimmed)
            || trimmed.contains("error[E")
            || trimmed.contains("error: could not compile ")
            || trimmed.contains("** BUILD FAILED **")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(exit: i64, log: &str) -> JobEvidence {
        JobEvidence {
            state: "failed".to_owned(),
            exit_status: Some(exit),
            signal_reason: None,
            log_tail: Some(log.to_owned()),
        }
    }

    /// The incident log from mono build 21619 (2026-10-20), as checkleft
    /// printed it before it had a distinct exit code for this case.
    const PR_DESCRIPTION_504_LOG: &str = "\
--- [checks] running checks
repobin: building //tools/checkleft:checkleft...
checkleft: PR description surface: UNAVAILABLE — GitHub API PR description lookup returned HTTP 504 Gateway Timeout
checks: running checks on 12 modified files
error[boss-ism/pr-text-leakage]: PR description could not be resolved; refusing to report clean. GitHub API PR description lookup returned HTTP 504 Gateway Timeout
  --> <pr description>
   = to resolve: Ensure GitHub authentication is available (CHECKLEFT_GH_TOKEN / CHECKS_GITHUB_TOKEN / GH_TOKEN / GITHUB_TOKEN, or `gh auth login`) and the API is reachable, then re-run. A check that cannot read the PR description must not pass.

warning[boss-ism/file-text-leakage]: something unrelated
summary: 1 error(s), 1 warning(s), 0 info finding(s)
^^^ +++
🚨 Error: The command exited with status 1
";

    fn download_line(cause: &str) -> String {
        format!(
            "ERROR: An error occurred during the fetch of repository 'foo':\n   Traceback\n\tError downloading [https://example.com/v404/foo.tar.gz] to /tmp/out/foo.tar.gz: {cause}"
        )
    }

    #[test]
    fn bazel_download_failures_need_a_retryable_cause() {
        for permanent in [
            "GET returned 404 Not Found",
            "GET returned 403 Forbidden",
            "GET returned 401 Unauthorized",
            "Checksum was abc but wanted def",
            "",
        ] {
            let verdict = classify_job(&failed(1, &download_line(permanent)));
            assert!(
                !matches!(verdict, Verdict::Transient { .. }),
                "{permanent:?} must not be retried: {verdict:?}"
            );
        }
        for retryable in [
            "Read timed out",
            "Connect timed out",
            "GET returned 503 Service Unavailable",
            "GET returned 502 Bad Gateway",
            "Connection reset",
        ] {
            let verdict = classify_job(&failed(1, &download_line(retryable)));
            assert!(
                matches!(
                    verdict,
                    Verdict::Transient {
                        signal: TransientSignal::UpstreamUnavailable,
                        ..
                    }
                ),
                "{retryable:?} should be transient: {verdict:?}"
            );
        }
    }

    #[test]
    fn retryable_download_followed_by_loading_terminator_is_still_transient() {
        let log = format!(
            "{}\nERROR: Build did NOT complete successfully\n",
            download_line("Read timed out")
        );
        let verdict = classify_job(&failed(1, &log));
        assert!(
            matches!(
                verdict,
                Verdict::Transient {
                    signal: TransientSignal::UpstreamUnavailable,
                    ..
                }
            ),
            "{verdict:?}"
        );
    }

    #[test]
    fn loading_defect_alongside_retryable_download_is_deterministic() {
        for defect in [
            "ERROR: no such target '//tools/foo:bar': target 'bar' not declared",
            "ERROR: no such package 'tools/foo': BUILD file not found",
            "ERROR: Target '//a:b' is not visible from target '//c:d'",
        ] {
            let log = format!(
                "{}\n{defect}\nERROR: Build did NOT complete successfully\n",
                download_line("Read timed out")
            );
            let verdict = classify_job(&failed(1, &log));
            assert!(
                matches!(verdict, Verdict::Deterministic { .. }),
                "{defect:?}: {verdict:?}"
            );
        }
    }

    #[test]
    fn in_repo_build_file_error_alongside_retryable_download_is_deterministic() {
        for defect in [
            "ERROR: /w/pkg/BUILD.bazel:3:1: syntax error at 'foo': expected value",
            "ERROR: /w/pkg/BUILD:7:5: name 'x' is not defined",
            "ERROR: /w/tools/defs.bzl:12:3: Traceback (most recent call last)",
        ] {
            let log = format!(
                "{}\n{defect}\nERROR: Build did NOT complete successfully\n",
                download_line("Read timed out")
            );
            let verdict = classify_job(&failed(1, &log));
            assert!(
                matches!(verdict, Verdict::Deterministic { .. }),
                "{defect}: {verdict:?}"
            );
        }
    }

    /// Reconstructed from Bazel's fetch-failure output shape (a failed
    /// repository fetch ending in a missing-package error and the bare
    /// loading terminator, with a "FAILED: Build did NOT complete" summary
    /// line). Paths and URLs are sanitized.
    const FETCH_FAILURE_LOG: &str = "\
Loading: 0 packages loaded
ERROR: An error occurred during the fetch of repository 'rules_foo+':
   Traceback (most recent call last):
\tFile \"/home/agent/.cache/bazel/external/bazel_tools/tools/build_defs/repo/http.bzl\", line 132, column 45, in _http_archive_impl
\t\tdownload_info = ctx.download_and_extract(
Error in download_and_extract: java.io.IOException: Error downloading [https://github.com/example/rules_foo/archive/v1.tar.gz] to /home/agent/.cache/bazel/external/rules_foo+/temp/v1.tar.gz: Read timed out
ERROR: no such package '@@rules_foo+//foo': java.io.IOException: Error downloading [https://github.com/example/rules_foo/archive/v1.tar.gz]: Read timed out
ERROR: Build did NOT complete successfully
";

    #[test]
    fn whole_fetch_failure_log_is_transient() {
        let verdict = classify_job(&failed(1, FETCH_FAILURE_LOG));
        assert!(matches!(verdict, Verdict::Transient { .. }), "{verdict:?}");
        let with_prefix = format!("{FETCH_FAILURE_LOG}FAILED: Build did NOT complete successfully\n");
        // The FAILED-prefixed summary is still a deterministic marker; Bazel
        // prints it after the loading terminator on analysis/build failures.
        assert!(matches!(
            classify_job(&failed(1, &with_prefix)),
            Verdict::Deterministic { .. }
        ));
    }

    #[test]
    fn external_repo_missing_package_from_failed_fetch_stays_transient() {
        let log = format!(
            "{}\nERROR: no such package '@@foo//bar': Error downloading\nERROR: Build did NOT complete successfully\n",
            download_line("Read timed out")
        );
        let verdict = classify_job(&failed(1, &log));
        assert!(matches!(verdict, Verdict::Transient { .. }), "{verdict:?}");
    }

    #[test]
    fn permanent_download_failure_vetoes_earlier_transient_evidence() {
        for permanent in [
            "Checksum was abc but wanted def",
            "GET returned 404 Not Found",
            "GET returned 401 Unauthorized",
            "GET returned 403 Forbidden",
        ] {
            let log = format!(
                "fetch: connection reset by peer\nGET returned HTTP 504\n{}",
                download_line(permanent)
            );
            let verdict = classify_job(&failed(1, &log));
            assert!(
                matches!(verdict, Verdict::Deterministic { .. }),
                "{permanent:?} after transient noise must be deterministic: {verdict:?}"
            );
        }
    }

    #[test]
    fn single_download_line_with_permanent_and_upstream_cause_is_not_retried() {
        let log = download_line("GET returned 404 Not Found after connection reset by peer");
        let verdict = classify_job(&failed(1, &log));
        assert!(matches!(verdict, Verdict::Deterministic { .. }), "{verdict:?}");
    }

    /// A real `boss-ism/pr-text-leakage` violation (mono build 20351).
    const PR_TEXT_LEAKAGE_LOG: &str = "\
checkleft: PR description surface: scanned (8804 bytes)
checks: running checks on 15 modified files
error[boss-ism/pr-text-leakage]: Do not refer to \"the operator\" in the PR description or commit message; state the reason directly instead of naming who asked for it.
  --> <pr description>
summary: 1 error(s), 0 warning(s), 0 info finding(s)
🚨 Error: The command exited with status 1
";

    /// A real test failure (mono build 20378, engine_lib_test shard 2).
    const BAZEL_TEST_FAILURE_LOG: &str = "\
INFO: From Testing //tools/boss/engine/core:engine_lib_test (shard 2 of 11):
FAIL: //tools/boss/engine/core:engine_lib_test (shard 2 of 11) (Exit 101) (see /mnt/ssd/bazel/testlogs/tools/boss/engine/core/engine_lib_test/shard_2_of_11/test.log)
INFO: Build completed, 1 test FAILED, 2012 total actions
//tools/boss/engine/core:engine_lib_test                                 FAILED in 1 out of 11 in 45.2s
Executed 1 out of 1 test: 1 fails locally.
🚨 Error: The command exited with status 1
";

    /// The main-branch exit-3 case (mono build 21555).
    const CHECKLEFT_TIMEOUT_EXIT3_LOG: &str = "\
--- [checks] running checks
error: GitHub API call timed out after 30 seconds while looking up the open PR for a branch
^^^ +++
🚨 Error: The command exited with status 3
";

    #[test]
    fn pr_description_504_refusal_is_transient_upstream() {
        let v = classify_job(&failed(1, PR_DESCRIPTION_504_LOG));
        match v {
            Verdict::Transient {
                signal,
                summary,
                evidence,
            } => {
                assert_eq!(signal, TransientSignal::UpstreamUnavailable);
                assert_eq!(summary, "HTTP 504");
                assert!(evidence.contains("HTTP 504 Gateway Timeout"), "{evidence}");
            }
            other => panic!("expected transient, got {other:?}"),
        }
    }

    #[test]
    fn pr_description_unavailable_with_exit_3_is_check_input_unavailable() {
        let v = classify_job(&failed(3, PR_DESCRIPTION_504_LOG));
        match v {
            Verdict::Transient { signal, summary, .. } => {
                assert_eq!(signal, TransientSignal::CheckInputUnavailable);
                assert_eq!(summary, "HTTP 504");
            }
            other => panic!("expected transient, got {other:?}"),
        }
    }

    #[test]
    fn github_timeout_exit_3_is_check_input_unavailable() {
        let v = classify_job(&failed(3, CHECKLEFT_TIMEOUT_EXIT3_LOG));
        match v {
            Verdict::Transient { signal, summary, .. } => {
                assert_eq!(signal, TransientSignal::CheckInputUnavailable);
                assert_eq!(summary, "GitHub API timeout");
            }
            other => panic!("expected transient, got {other:?}"),
        }
    }

    #[test]
    fn real_lint_finding_is_deterministic() {
        let v = classify_job(&failed(1, PR_TEXT_LEAKAGE_LOG));
        match v {
            Verdict::Deterministic { summary, evidence } => {
                assert_eq!(summary, "check finding");
                assert!(evidence.starts_with("error[boss-ism/pr-text-leakage]"), "{evidence}");
            }
            other => panic!("expected deterministic, got {other:?}"),
        }
    }

    #[test]
    fn real_test_failure_is_deterministic() {
        let v = classify_job(&failed(1, BAZEL_TEST_FAILURE_LOG));
        match v {
            Verdict::Deterministic { summary, evidence } => {
                assert_eq!(summary, "test target failed");
                assert!(evidence.starts_with("FAIL: //tools/boss/engine/core:engine_lib_test"));
            }
            other => panic!("expected deterministic, got {other:?}"),
        }
    }

    #[test]
    fn upstream_signature_next_to_a_test_failure_is_still_deterministic() {
        // A flaky-network warning mid-log must not launder a real failure.
        let log = format!("WARNING: Remote Cache: HTTP 503 from cache\n{BAZEL_TEST_FAILURE_LOG}");
        assert!(matches!(classify_job(&failed(1, &log)), Verdict::Deterministic { .. }));
    }

    #[test]
    fn upstream_noise_before_an_analysis_failure_is_still_deterministic() {
        let log = "WARNING: Remote Cache: 503 Service Unavailable\n\
ERROR: /w/BUILD.bazel:3:10: in rust_library rule //x:y: target '//a:b' is not visible\n\
ERROR: Analysis of target '//x:y' failed; build aborted\n\
ERROR: Build did NOT complete successfully\n";
        assert!(matches!(classify_job(&failed(1, log)), Verdict::Deterministic { .. }));
    }

    #[test]
    fn exit_3_without_checkleft_corroboration_is_indeterminate() {
        // Exit 3 alone (e.g. a shallow clone with no merge base) is not
        // evidence of a transient fault.
        let v = classify_job(&failed(3, "checkleft: could not determine changes: no merge base\n"));
        assert!(matches!(v, Verdict::Indeterminate { .. }), "{v:?}");
    }

    #[test]
    fn agent_stop_signal_is_transient_regardless_of_log() {
        let evidence = JobEvidence {
            state: "failed".to_owned(),
            exit_status: Some(-1),
            signal_reason: Some("agent_stop".to_owned()),
            log_tail: Some(BAZEL_TEST_FAILURE_LOG.to_owned()),
        };
        match classify_job(&evidence) {
            Verdict::Transient { signal, summary, .. } => {
                assert_eq!(signal, TransientSignal::AgentLost);
                assert_eq!(summary, "agent stopped");
            }
            other => panic!("expected transient, got {other:?}"),
        }
    }

    #[test]
    fn missing_exit_status_is_agent_lost() {
        let evidence = JobEvidence {
            state: "failed".to_owned(),
            exit_status: Some(-1),
            signal_reason: None,
            log_tail: None,
        };
        assert!(matches!(
            classify_job(&evidence),
            Verdict::Transient {
                signal: TransientSignal::AgentLost,
                ..
            }
        ));
    }

    #[test]
    fn cancel_signal_is_not_transient() {
        let evidence = JobEvidence {
            state: "canceled".to_owned(),
            exit_status: None,
            signal_reason: Some("cancel".to_owned()),
            log_tail: None,
        };
        assert!(matches!(classify_job(&evidence), Verdict::Indeterminate { .. }));
    }

    #[test]
    fn plain_exit_1_without_evidence_is_indeterminate() {
        let v = classify_job(&failed(
            1,
            "some unrelated output\n🚨 Error: The command exited with status 1\n",
        ));
        match v {
            Verdict::Indeterminate { reason } => assert!(reason.contains("exit_status=1"), "{reason}"),
            other => panic!("expected indeterminate, got {other:?}"),
        }
    }

    #[test]
    fn verdict_accessors_name_kind_summary_and_evidence() {
        let v = classify_job(&failed(1, PR_DESCRIPTION_504_LOG));
        assert_eq!(v.kind(), "transient");
        assert_eq!(v.summary(), "HTTP 504");
        assert!(v.evidence().contains("HTTP 504"));
        let d = classify_job(&failed(1, PR_TEXT_LEAKAGE_LOG));
        assert_eq!(d.kind(), "deterministic");
        let i = classify_job(&failed(1, "nothing\n"));
        assert_eq!(i.kind(), "indeterminate");
    }

    #[test]
    fn signal_round_trips_through_its_string_form() {
        for signal in [
            TransientSignal::AgentLost,
            TransientSignal::ResourceKill,
            TransientSignal::CheckInputUnavailable,
            TransientSignal::UpstreamUnavailable,
            TransientSignal::DiskFull,
            TransientSignal::BazelExit34,
            TransientSignal::BazelExit36,
            TransientSignal::CacheIoError,
            TransientSignal::BazelExternalRepoCorrupt,
            TransientSignal::RemoteExecutionUnavailable,
        ] {
            assert_eq!(TransientSignal::parse(signal.as_str()), Some(signal));
        }
        assert_eq!(TransientSignal::parse("bogus"), None);
    }

    #[test]
    fn table_driven_infra_signatures_and_non_infra_controls() {
        // Real incident excerpts (spinyfin/mono PR #4299, 2026-12-05) plus each
        // required infrastructure class and non-infra controls.
        const BUILD_32156_DISK_FULL_LOG: &str = "\
INFO: Analyzed 412 targets (0 packages loaded, 0 targets configured).
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/engine/work-db/BUILD.bazel:6:13: Compiling Rust rlib boss_work_db (64 files) failed: java.io.IOException: /Volumes/ssd/bazel/disk_cache/cas/a1/a1b2c3d4 (No space left on device)
INFO: Elapsed time: 18.421s, Critical Path: 9.12s
FAILED: Build did NOT complete successfully
🚨 Error: The command exited with status 1
";
        const BUILD_32182_ARG_TOO_LONG_NON_INFRA_LOG: &str = "\
INFO: From Testing //tools/boss/engine/core:engine_lib_test (shard 4 of 11):
thread 'dispatch::tests::launch_cmd' panicked at tools/boss/engine/core/src/dispatch.rs:142:9:
called `Result::unwrap()` on an `Err` value: Os { code: 7, kind: ArgumentListTooLong, message: \"Argument list too long\" }
FAIL: //tools/boss/engine/core:engine_lib_test (shard 4 of 11) (Exit 101) (see /Volumes/ssd/bazel/testlogs/tools/boss/engine/core/engine_lib_test/shard_4_of_11/test.log)
INFO: Build completed, 1 test FAILED, 845 total actions
FAILED: Build did NOT complete successfully
🚨 Error: The command exited with status 3
";
        const BUILD_32196_BAZEL_EXIT_34_LOG: &str = "\
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/engine/core/BUILD.bazel:14:13: Compiling Rust rlib boss_engine (128 files) failed: (Exit 34): process_wrapper failed: error executing Rustc command
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/engine/core/BUILD.bazel:14:13: Clippy boss_engine failed: (Exit 34): process_wrapper failed
FAILED: Build did NOT complete successfully
🚨 Error: The command exited with status 1
";
        const CACHE_IO_EXCEPTION_LOG: &str = "\
ERROR: Failed to upload outputs to remote cache: java.io.IOException: Remote Cache write failed: Broken pipe
FAILED: Build did NOT complete successfully
🚨 Error: The command exited with status 1
";
        const BZLMOD_EXTERNAL_REPO_CORRUPT_LOG: &str = "\
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/cli/BUILD.bazel:10:12: no such target '@@rules_rust++crate+mono_crates//:tokio': repository '@@rules_rust++crate+mono_crates' has no package ''
ERROR: Analysis of target '//tools/boss/cli:boss' failed; build aborted
ERROR: Build did NOT complete successfully
";
        const REMOTE_EXEC_UNAVAILABLE_LOG: &str = "\
ERROR: Failed to query remote execution capabilities: UNAVAILABLE: io exception (grpcs://remote.example:443)
ERROR: Build did NOT complete successfully
🚨 Error: The command exited with status 36
";
        const AGENT_DISCONNECTED_LOG: &str = "\
Running commands on rascal
Agent disconnected while running job
🚨 Error: The command exited with status -1
";
        const ENOSPC_LOG: &str = "\
fatal: write error: ENOSPC while writing packfile
🚨 Error: The command exited with status 128
";
        const HOST_NAME_ONLY_LOG: &str = "\
Running on agent rascal-1
error: assertion failed in integration harness
🚨 Error: The command exited with status 1
";
        const IN_REPO_NO_PACKAGE_NON_INFRA_LOG: &str = "\
ERROR: no such package 'tools/boss/missing': BUILD file not found in directory 'tools/boss/missing' of main repository
ERROR: Analysis of target '//tools/boss/missing:all' failed; build aborted
ERROR: Build did NOT complete successfully
";

        struct Case<'a> {
            name: &'a str,
            evidence: JobEvidence,
            expected_kind: &'a str,
            expected_signal: Option<TransientSignal>,
            expected_summary: Option<&'a str>,
        }

        let cases = [
            Case {
                name: "build 32156 rascal disk_cache No space left on device",
                evidence: failed(1, BUILD_32156_DISK_FULL_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::DiskFull),
                expected_summary: Some("disk full"),
            },
            Case {
                name: "build 32182 empiricist ArgumentListTooLong is NON-infra deterministic",
                evidence: failed(3, BUILD_32182_ARG_TOO_LONG_NON_INFRA_LOG),
                expected_kind: "deterministic",
                expected_signal: None,
                expected_summary: Some("test target failed"),
            },
            Case {
                name: "build 32196 rascal Rust compile and Clippy Exit 34",
                evidence: failed(1, BUILD_32196_BAZEL_EXIT_34_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::BazelExit34),
                expected_summary: Some("Bazel exit 34"),
            },
            Case {
                name: "structured Bazel exit_status 34 without log",
                evidence: JobEvidence {
                    state: "failed".into(),
                    exit_status: Some(34),
                    signal_reason: None,
                    log_tail: None,
                },
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::BazelExit34),
                expected_summary: Some("Bazel exit 34"),
            },
            Case {
                name: "exit 34 with a concrete test failure is a change defect",
                evidence: JobEvidence {
                    state: "failed".into(),
                    exit_status: Some(34),
                    signal_reason: None,
                    log_tail: Some("FAIL: //tools/boss/engine/core:engine_lib_test (Exit 101)\n".into()),
                },
                expected_kind: "deterministic",
                expected_signal: None,
                expected_summary: Some("test target failed"),
            },
            Case {
                name: "structured Bazel exit_status 36 without log is local environmental",
                evidence: JobEvidence {
                    state: "failed".into(),
                    exit_status: Some(36),
                    signal_reason: None,
                    log_tail: None,
                },
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::BazelExit36),
                expected_summary: Some("Bazel exit 36"),
            },
            Case {
                name: "ENOSPC error without disk_cache path",
                evidence: failed(128, ENOSPC_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::DiskFull),
                expected_summary: Some("disk full"),
            },
            Case {
                name: "java.io.IOException from remote cache",
                evidence: failed(1, CACHE_IO_EXCEPTION_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::CacheIoError),
                expected_summary: Some("Bazel cache I/O error"),
            },
            Case {
                name: "bzlmod external repo has no package corruption",
                evidence: failed(1, BZLMOD_EXTERNAL_REPO_CORRUPT_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::BazelExternalRepoCorrupt),
                expected_summary: Some("external repo corruption"),
            },
            Case {
                name: "remote execution capabilities query unavailable",
                evidence: failed(36, REMOTE_EXEC_UNAVAILABLE_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::RemoteExecutionUnavailable),
                expected_summary: Some("remote execution unavailable"),
            },
            Case {
                name: "Buildkite job state expired",
                evidence: JobEvidence {
                    state: "expired".into(),
                    exit_status: None,
                    signal_reason: None,
                    log_tail: None,
                },
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::AgentLost),
                expected_summary: Some("job expired"),
            },
            Case {
                name: "Buildkite agent disconnected log line",
                evidence: failed(1, AGENT_DISCONNECTED_LOG),
                expected_kind: "transient",
                expected_signal: Some(TransientSignal::AgentLost),
                expected_summary: Some("agent disconnected"),
            },
            Case {
                name: "host name rascal alone without infra signature is NOT infra",
                evidence: failed(1, HOST_NAME_ONLY_LOG),
                expected_kind: "indeterminate",
                expected_signal: None,
                expected_summary: None,
            },
            Case {
                name: "in-repo missing package is deterministic, not external repo corruption",
                evidence: failed(1, IN_REPO_NO_PACKAGE_NON_INFRA_LOG),
                expected_kind: "deterministic",
                expected_signal: None,
                expected_summary: Some("build loading failed"),
            },
        ];

        for case in cases {
            let verdict = classify_job(&case.evidence);
            assert_eq!(verdict.kind(), case.expected_kind, "case {:?}: {verdict:?}", case.name);
            if let Some(expected_sig) = case.expected_signal {
                match &verdict {
                    Verdict::Transient { signal, .. } => {
                        assert_eq!(*signal, expected_sig, "case {:?}: {verdict:?}", case.name);
                    }
                    other => panic!("case {:?}: expected transient, got {other:?}", case.name),
                }
            }
            if let Some(expected_sum) = case.expected_summary {
                assert_eq!(verdict.summary(), expected_sum, "case {:?}: {verdict:?}", case.name);
            }
        }
    }

    #[test]
    fn clean_buildkite_log_strips_timestamp_and_colour_escapes() {
        let raw = "\u{1b}_bk;t=1792517979290\u{07}\u{1b}[1;31merror\u{1b}[0m[\u{1b}[38;5;244mboss-ism/x\u{1b}[0m]: msg\r\r\n\u{1b}_bk;t=1\u{07}next\r\n";
        assert_eq!(clean_buildkite_log(raw), "error[boss-ism/x]: msg\nnext\n");
    }

    #[test]
    fn clean_buildkite_log_strips_apc_timestamp_sequences() {
        let raw = "plain\u{1b}_bk;t=42\u{07} text\u{1b}_bk;t=100\u{07}\n";
        assert_eq!(clean_buildkite_log(raw), "plain text\n");
    }

    #[test]
    fn clippy_lint_failure_with_non_fatal_enospc_warning_is_not_disk_full() {
        let separate_action_warning = "\
INFO: From Compiling Rust bin //pkg:other (Rustc):
warning: stripping debug info with `rust-objcopy` failed: exit status: 1
  |
  = note: LLVM ERROR: IO failure on output stream: No space left on device

warning: 1 warning emitted
ERROR: /build/repo/pkg/BUILD.bazel:122:10: Running Clippy on //pkg:lib failed: (Exit 1): process_wrapper failed
error: this expression creates a reference which is immediately dereferenced by the compiler
  --> pkg/lib.rs:10:5
   |
   = note: `-D clippy::needless-borrow` implied by `-D warnings`
error: could not compile `pkg` (lib) due to 1 previous error
FAILED: Build did NOT complete successfully
";
        let verdict = classify_job(&failed(1, separate_action_warning));
        assert!(
            matches!(verdict, Verdict::Deterministic { .. }),
            "Clippy lint with earlier non-fatal ENOSPC warning must not classify as disk_full: {verdict:?}"
        );

        let same_action_warning = "\
ERROR: /build/repo/pkg/BUILD.bazel:122:10: Running Clippy on //pkg:lib failed: (Exit 1): process_wrapper failed
warning: stripping debug info with `rust-objcopy` failed: exit status: 1
  |
  = note: LLVM ERROR: IO failure on output stream: No space left on device
error: this expression creates a reference which is immediately dereferenced by the compiler
  --> pkg/lib.rs:10:5
   |
   = note: `-D clippy::needless-borrow` implied by `-D warnings`
FAILED: Build did NOT complete successfully
";
        let verdict = classify_job(&failed(1, same_action_warning));
        assert!(
            matches!(verdict, Verdict::Deterministic { .. }),
            "Clippy lint with in-action non-fatal ENOSPC warning must not classify as disk_full: {verdict:?}"
        );
    }

    #[test]
    fn retry_budget_is_per_head_and_counts_every_requested_retry() {
        let budget = TRANSIENT_RETRY_BUDGET_PER_HEAD;
        assert!(retry_allowed(0, 1, budget));
        assert!(retry_allowed(0, 2, budget));
        assert!(retry_allowed(1, 1, budget));
        assert!(
            !retry_allowed(1, 2, budget),
            "two failing checks after one retry exceed the budget"
        );
        assert!(!retry_allowed(2, 1, budget), "budget exhausted after two retries");
        assert!(!retry_allowed(0, 3, budget));
    }

    #[test]
    fn ambiguous_for_coordinator_matches_timeouts_network_flakes_and_crashes_not_code_defects() {
        let timeout_ev = failed(
            3,
            "TIMEOUT: //tools/boss/engine/core:integration_test (Summary)\nFAILED: Build did NOT complete successfully",
        );
        let timeout_v = classify_job(&timeout_ev);
        assert!(is_ambiguous_for_coordinator(&timeout_ev, &timeout_v));

        let network_ev = failed(
            1,
            "error sending request for url (https://static.crates.io/crates/foo): connection closed before message completed\nFAILED: Build did NOT complete successfully",
        );
        let network_v = classify_job(&network_ev);
        assert!(is_ambiguous_for_coordinator(&network_ev, &network_v));

        let crash_ev = failed(137, "FATAL: bazel crashed due to an internal error");
        let crash_v = classify_job(&crash_ev);
        assert!(is_ambiguous_for_coordinator(&crash_ev, &crash_v));

        let compile_ev = failed(
            1,
            "error[E0308]: mismatched types\nFAILED: Build did NOT complete successfully",
        );
        let compile_v = classify_job(&compile_ev);
        assert!(!is_ambiguous_for_coordinator(&compile_ev, &compile_v));

        let test_fail_ev = failed(3, "FAIL: //tools/boss/engine/core:unit_test (see /tmp/test.log)");
        let test_fail_v = classify_job(&test_fail_ev);
        assert!(!is_ambiguous_for_coordinator(&test_fail_ev, &test_fail_v));

        let lint_ev = failed(1, "error[boss-ism/file-text-leakage]: internal id leaked");
        let lint_v = classify_job(&lint_ev);
        assert!(!is_ambiguous_for_coordinator(&lint_ev, &lint_v));

        let infra_ev = failed(1, "java.io.IOException: No space left on device");
        let infra_v = classify_job(&infra_ev);
        assert!(!is_ambiguous_for_coordinator(&infra_ev, &infra_v));
    }

    /// Verbatim excerpt from spinyfin/mono#5872 build 43590
    /// (job 01a2ce91-7adf-4645-b63e-133944da5347, host empiricist-2).
    const CI_ENV_REMOTE_EXECUTOR_RBE_LOCAL_LOG: &str = "\
[ci-env] the remote executor at rbe.local port 50051 did not accept a connection within 5s; retrying in 19s (19s of the 180s retry window remaining)
^^^ +++
[ci-env] error: the remote executor at rbe.local port 50051 did not accept a connection within 5s after a 180s retry window
^^^ +++
🚨 Error: The command exited with status 1
";

    /// Verbatim excerpt from spinyfin/mono#5872 build 43590
    /// (`mac-app-build`, job 01a2ce94-8ee0-4f51-b4b3-03f148458da0, host rascal-2).
    const CI_ENV_REMOTE_EXECUTOR_RBE_DUBH_ORG_LOG: &str = "\
[ci-env] error: the remote executor at rbe.dubh.org port 50051 did not accept a connection within 5s after a 180s retry window
";

    #[test]
    fn ci_env_remote_executor_connect_timeout_is_transient_infra() {
        for (name, log, expected_line) in [
            (
                "rbe.local",
                CI_ENV_REMOTE_EXECUTOR_RBE_LOCAL_LOG,
                "[ci-env] error: the remote executor at rbe.local port 50051 did not accept a connection within 5s after a 180s retry window",
            ),
            (
                "rbe.dubh.org",
                CI_ENV_REMOTE_EXECUTOR_RBE_DUBH_ORG_LOG,
                "[ci-env] error: the remote executor at rbe.dubh.org port 50051 did not accept a connection within 5s after a 180s retry window",
            ),
            (
                "arbitrary host/port/timings",
                "[ci-env] error: the remote executor at rbe-alt.internal.example port 8443 did not accept a connection within 12s after a 300s retry window\n",
                "[ci-env] error: the remote executor at rbe-alt.internal.example port 8443 did not accept a connection within 12s after a 300s retry window",
            ),
        ] {
            let verdict = classify_job(&failed(1, log));
            match verdict {
                Verdict::Transient {
                    signal,
                    summary,
                    evidence,
                } => {
                    assert_eq!(signal, TransientSignal::RemoteExecutionUnavailable, "{name}");
                    assert_eq!(summary, "remote execution unavailable", "{name}");
                    assert_eq!(evidence, expected_line, "{name}");
                }
                other => panic!("{name}: expected transient, got {other:?}"),
            }
        }
    }

    #[test]
    fn ci_env_connect_failure_requires_terminal_error() {
        let error = CI_ENV_REMOTE_EXECUTOR_RBE_DUBH_ORG_LOG.trim();
        for suffix in [
            "\nmore step output\nERROR: Build did NOT complete successfully\n",
            "\nmore step output\nERROR: Build did NOT complete successfully\n🚨 Error: The command exited with status 1\n--- Running global post-command hook\n",
        ] {
            let verdict = classify_job(&failed(1, &format!("{error}{suffix}")));
            assert!(!matches!(verdict, Verdict::Transient { .. }), "{verdict:?}");
        }
        for suffix in [
            "\n\n^^^ +++\n",
            "\n^^^ +++\n\n🚨 Error: The command exited with status 1\n--- Running global post-command hook\nhook output\n",
        ] {
            let verdict = classify_job(&failed(1, &format!("{error}{suffix}")));
            assert!(matches!(verdict, Verdict::Transient { .. }), "{verdict:?}");
        }
    }

    #[test]
    fn ci_env_connect_failure_in_action_output_does_not_mask_defect() {
        let log = format!(
            "ERROR: /workspace/pkg/BUILD.bazel:1:1: Generating output failed (Exit 1)\n{}",
            CI_ENV_REMOTE_EXECUTOR_RBE_DUBH_ORG_LOG
        );
        let verdict = classify_job_with_options(
            &failed(1, &log),
            ClassifyOptions {
                ci_env_remote_executor_connect_failure: false,
            },
        );
        assert!(matches!(verdict, Verdict::Deterministic { .. }), "{verdict:?}");
    }

    #[test]
    fn ci_env_remote_executor_retrying_then_test_failure_is_not_infra() {
        let log = "\
[ci-env] the remote executor at rbe.local port 50051 did not accept a connection within 5s; retrying in 5s (175s of the 180s retry window remaining)
[ci-env] the remote executor at rbe.dubh.org port 50051 did not accept a connection within 5s; retrying in 10s (165s of the 180s retry window remaining)
--- [ci-env] remote execution on: connected
INFO: From Testing //tools/boss/engine/ci-log-reader:ci-log-reader_test:
FAIL: //tools/boss/engine/ci-log-reader:ci-log-reader_test (Exit 101)
INFO: Build completed, 1 test FAILED, 10 total actions
🚨 Error: The command exited with status 1
";
        let verdict = classify_job(&failed(1, log));
        assert!(
            matches!(verdict, Verdict::Deterministic { .. }),
            "retrying then failing a test must be deterministic, got {verdict:?}"
        );

        let retry_only_log = "\
[ci-env] the remote executor at rbe.local port 50051 did not accept a connection within 5s; retrying in 19s (19s of the 180s retry window remaining)
some unrelated failure without terminal error line
🚨 Error: The command exited with status 1
";
        let retry_only_verdict = classify_job(&failed(1, retry_only_log));
        assert!(
            matches!(retry_only_verdict, Verdict::Indeterminate { .. }),
            "retrying line without terminal error must stay indeterminate, got {retry_only_verdict:?}"
        );
    }

    #[test]
    fn ci_env_remote_executor_connect_timeout_flag_off_restores_indeterminate() {
        let flag_off = ClassifyOptions {
            ci_env_remote_executor_connect_failure: false,
        };
        for log in [
            CI_ENV_REMOTE_EXECUTOR_RBE_LOCAL_LOG,
            CI_ENV_REMOTE_EXECUTOR_RBE_DUBH_ORG_LOG,
        ] {
            let verdict = classify_job_with_options(&failed(1, log), flag_off);
            match verdict {
                Verdict::Indeterminate { reason } => {
                    assert_eq!(reason, "no transient evidence (state=failed, exit_status=1)");
                }
                other => panic!("expected indeterminate when flag is off, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
#[path = "resource_kill_tests.rs"]
mod resource_kill_tests;
