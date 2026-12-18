//! Phase-aware run of `claude -p /usage`.
//!
//! The probe deadline covers a whole cold start: launching the process, the
//! CLI loading settings and credentials and making its start-up requests, the
//! usage request itself, printing the answer, and then the CLI shutting down
//! and every holder of its output pipes closing them. `Command::output()`
//! reports all of that as one event, so a CLI that answered in a second and
//! then lingered looks exactly like one that never answered, and the answer
//! is thrown away with the timeout.
//!
//! This runner watches the phases separately. A complete answer is kept even
//! when the exit or the pipes are slow, a timeout says how far the run got,
//! and an attempt that is given up on has its whole process group stopped so
//! descendants (hooks, MCP servers) cannot pile up across repeated probes.
//! The answer deadline itself is the caller's and is not extended here.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::time::Instant;

/// How often the runner asks whether the CLI itself has exited.
const EXIT_POLL: Duration = Duration::from_millis(25);

/// How long to collect what a stopped group had already written. Its pipes
/// close as soon as every writer is gone; this only bounds a descendant that
/// left the group and still holds them.
const STOPPED_DRAIN: Duration = Duration::from_millis(250);

/// Time budgets for one run.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    /// No complete answer by then is a timeout.
    pub(super) answer_deadline: Duration,
    /// How long a CLI that has already answered may take to exit on its own
    /// before it is stopped and its answer used. Never extends the deadline.
    pub(super) exit_grace: Duration,
    /// How long the output pipes may stay open after the CLI has exited (a
    /// descendant inherited them) before the group is stopped and the output
    /// received so far is used. Never extends the deadline.
    pub(super) drain_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            answer_deadline: crate::DEFAULT_PROBE_TIMEOUT,
            // These graces only bound shutdown after an answer or process
            // exit; they never shorten time available for a CLI answer.
            exit_grace: Duration::from_secs(5),
            drain_grace: Duration::from_millis(500),
        }
    }
}

/// How one run ended.
#[derive(Debug)]
pub(super) enum UsageRun {
    /// The CLI exited. `stdout` and `stderr` are everything received; when a
    /// descendant kept the pipes open past the drain grace the group was
    /// stopped and they hold what had arrived by then.
    Exited {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// A complete answer arrived but the CLI did not exit; it was stopped.
    Answered { stdout: Vec<u8> },
    /// No complete answer arrived inside the deadline; the group was stopped.
    TimedOut { stall: Stall },
}

/// How far a timed-out run got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stall {
    /// The CLI started but wrote nothing to stdout.
    NoOutput,
    /// The CLI wrote to stdout, but not a complete answer.
    IncompleteOutput,
}

impl Stall {
    /// Short, content-free description for the failure reason.
    pub(super) fn describe(self) -> &'static str {
        match self {
            Stall::NoOutput => "claude started but printed nothing",
            Stall::IncompleteOutput => "claude printed output but no complete answer",
        }
    }
}

/// The spawned CLI and the process group it leads.
///
/// Dropping this before [`Group::reap`] kills the whole group, so a probe
/// future that is cancelled cannot leave the CLI or its descendants running.
/// The group is only ever signalled while its leader is unreaped: the leader's
/// pid is the group id, and an unreaped leader keeps that id from being reused
/// by an unrelated process.
struct Group {
    child: tokio::process::Child,
    unreaped: Option<u32>,
}

impl Group {
    fn kill(&self) {
        if let Some(pgid) = self.unreaped {
            boss_command_runner::kill_process_group(pgid);
        }
    }

    fn exited(&self) -> bool {
        // An error means the child is not ours to wait on any more; reaping
        // reports what actually happened.
        self.unreaped
            .is_none_or(|pid| boss_command_runner::child_exited_without_reaping(pid).unwrap_or(true))
    }

    async fn reap(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.unreaped = None;
        Ok(status)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Offsets from the start of the run at which each phase was first seen.
#[derive(Default)]
struct Seen {
    first_output: Option<Duration>,
    answered: Option<Duration>,
    exited: Option<Duration>,
}

/// True once `stdout` holds the CLI's whole JSON envelope.
fn is_complete_answer(stdout: &[u8]) -> bool {
    let text = stdout.trim_ascii();
    text.last() == Some(&b'}') && serde_json::from_slice::<serde_json::Value>(text).is_ok_and(|value| value.is_object())
}

/// When to stop waiting: the deadline, or sooner once only the exit or the
/// pipes are outstanding.
fn cutoff(started: Instant, seen: &Seen, limits: &Limits) -> Instant {
    let deadline = started + limits.answer_deadline;
    match (seen.exited, seen.answered) {
        (Some(exited), _) => deadline.min(started + exited + limits.drain_grace),
        (None, Some(answered)) => deadline.min(started + answered + limits.exit_grace),
        (None, None) => deadline,
    }
}

/// Append what is left in `pipe` until it closes.
async fn read_rest(open: bool, pipe: &mut (impl tokio::io::AsyncRead + Unpin), into: &mut Vec<u8>) {
    if !open {
        return;
    }
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(n) if n > 0 => into.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
}

/// Run `command` in its own process group and report how it ended.
///
/// Returns `Err` only when the process could not be started or waited on.
pub(super) async fn run(mut command: tokio::process::Command, limits: Limits) -> std::io::Result<UsageRun> {
    let started = Instant::now();
    command
        .process_group(0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let spawned = started.elapsed();
    let pipes = (child.stdout.take(), child.stderr.take());
    let mut group = Group {
        unreaped: child.id(),
        child,
    };
    let (Some(mut stdout), Some(mut stderr)) = pipes else {
        return Err(std::io::Error::other("claude output was not captured"));
    };

    let mut seen = Seen::default();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_open, mut err_open) = (true, true);
    let (mut out_chunk, mut err_chunk) = ([0u8; 4096], [0u8; 4096]);
    let mut exit_poll = tokio::time::interval(EXIT_POLL);
    exit_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    while seen.exited.is_none() || out_open || err_open {
        tokio::select! {
            read = stdout.read(&mut out_chunk), if out_open => match read {
                Ok(n) if n > 0 => {
                    out.extend_from_slice(&out_chunk[..n]);
                    if seen.first_output.is_none() {
                        seen.first_output = Some(started.elapsed());
                    }
                    if seen.answered.is_none() && is_complete_answer(&out) {
                        seen.answered = Some(started.elapsed());
                    }
                }
                _ => out_open = false,
            },
            read = stderr.read(&mut err_chunk), if err_open => match read {
                Ok(n) if n > 0 => err.extend_from_slice(&err_chunk[..n]),
                _ => err_open = false,
            },
            _ = exit_poll.tick(), if seen.exited.is_none() => {
                if group.exited() {
                    seen.exited = Some(started.elapsed());
                }
            }
            () = tokio::time::sleep_until(cutoff(started, &seen, &limits)) => break,
        }
    }

    let finished = seen.exited.is_some() && !out_open && !err_open;
    if !finished {
        // The CLI may have exited since the last poll; its real status is
        // then still the right thing to classify.
        if seen.exited.is_none() && group.exited() {
            seen.exited = Some(started.elapsed());
        }
    }
    // Even after a clean exit and EOF, descendants may still be running with
    // their output redirected. Stop the owned group while its leader is still
    // unreaped, so no helper survives a completed probe either.
    group.kill();
    let status = group.reap().await?;
    if !finished {
        // On a busy host the cutoff can win the race against output that was
        // already written. Nothing can be written after the stop, so what is
        // left in the pipes is still the run's own output, not extra time.
        let rest = async {
            tokio::join!(
                read_rest(out_open, &mut stdout, &mut out),
                read_rest(err_open, &mut stderr, &mut err)
            )
        };
        let _ = tokio::time::timeout(STOPPED_DRAIN, rest).await;
        if seen.first_output.is_none() && !out.is_empty() {
            seen.first_output = Some(started.elapsed());
        }
        if seen.answered.is_none() && is_complete_answer(&out) {
            seen.answered = Some(started.elapsed());
        }
    }

    let (end, run) = if seen.exited.is_some() {
        let end = if finished { "exited" } else { "exited_output_held" };
        (
            end,
            UsageRun::Exited {
                status,
                stdout: out,
                stderr: err,
            },
        )
    } else if seen.answered.is_some() {
        ("answered_then_stopped", UsageRun::Answered { stdout: out })
    } else if seen.first_output.is_some() {
        (
            "timed_out",
            UsageRun::TimedOut {
                stall: Stall::IncompleteOutput,
            },
        )
    } else {
        ("timed_out", UsageRun::TimedOut { stall: Stall::NoOutput })
    };
    // Durations and an outcome class only: never output, arguments or
    // environment, so nothing the CLI printed can reach the log.
    let millis = |offset: Option<Duration>| offset.map(|offset| offset.as_millis() as u64);
    tracing::info!(
        end,
        spawn_ms = spawned.as_millis() as u64,
        first_output_ms = ?millis(seen.first_output),
        answer_ms = ?millis(seen.answered),
        exit_ms = ?millis(seen.exited),
        total_ms = started.elapsed().as_millis() as u64,
        "driver_quota: claude /usage phases",
    );
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_json_object_counts_as_an_answer() {
        assert!(is_complete_answer(
            br#"{"is_error":false,"result":"Current week: 3% used"}"#
        ));
        assert!(is_complete_answer(b"  {\"result\":\"a } inside text\"}\n"));
        assert!(!is_complete_answer(b""));
        assert!(!is_complete_answer(br#"{"is_error":false,"result":"Current week"#));
        assert!(
            !is_complete_answer(br#"{"result":{"nested":1}"#),
            "inner brace closed, envelope not"
        );
        assert!(!is_complete_answer(b"warning: something\n"));
        assert!(!is_complete_answer(b"[1, 2]"));
    }

    fn limits() -> Limits {
        Limits {
            answer_deadline: Duration::from_secs(25),
            exit_grace: Duration::from_secs(5),
            drain_grace: Duration::from_millis(500),
        }
    }

    #[test]
    fn nothing_seen_waits_the_whole_deadline_and_no_longer() {
        let started = Instant::now();
        assert_eq!(
            cutoff(started, &Seen::default(), &limits()),
            started + Duration::from_secs(25)
        );
    }

    #[test]
    fn an_answer_shortens_the_wait_to_the_exit_grace() {
        let started = Instant::now();
        let seen = Seen {
            first_output: Some(Duration::from_secs(1)),
            answered: Some(Duration::from_secs(1)),
            exited: None,
        };
        assert_eq!(cutoff(started, &seen, &limits()), started + Duration::from_secs(6));
    }

    #[test]
    fn an_exit_shortens_the_wait_to_the_drain_grace() {
        let started = Instant::now();
        let seen = Seen {
            first_output: None,
            answered: None,
            exited: Some(Duration::from_secs(2)),
        };
        assert_eq!(cutoff(started, &seen, &limits()), started + Duration::from_millis(2500));
    }

    #[test]
    fn a_grace_never_reaches_past_the_deadline() {
        let started = Instant::now();
        let late = Some(Duration::from_secs(24));
        let answered = Seen {
            first_output: late,
            answered: late,
            exited: None,
        };
        assert_eq!(cutoff(started, &answered, &limits()), started + Duration::from_secs(25));
        let exited = Seen {
            first_output: None,
            answered: None,
            exited: Some(Duration::from_millis(24_900)),
        };
        assert_eq!(cutoff(started, &exited, &limits()), started + Duration::from_secs(25));
    }
}
