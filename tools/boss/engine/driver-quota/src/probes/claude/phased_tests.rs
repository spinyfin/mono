//! The Claude quota probe run against stub `claude` scripts: prompt, slow,
//! unresponsive and half-finished answers, answers followed by a CLI or a
//! descendant that will not finish, repeated cycles through the cache, and
//! the kill switch. Never starts a vendor CLI or reads a real credential.
use super::*;
use crate::admission_transport_tests::{FixtureDir, assert_gone, wait_for_pid_file};
use crate::cache::QuotaCache;
use boss_protocol::DriverQuotaEntry;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// Long enough that a stub which answers is never cut off on a loaded host.
const ROOMY: Duration = Duration::from_secs(20);
/// Deadline for stubs that never answer, so the test only waits this long.
const SHORT: Duration = Duration::from_secs(3);

fn envelope(percent: u32) -> String {
    format!(r#"{{"is_error":false,"result":"Current week (all models): {percent}% used"}}"#)
}

fn phased(program: PathBuf, answer_deadline: Duration) -> ClaudeQuotaProbe {
    ClaudeQuotaProbe {
        program,
        limits: usage_run::Limits {
            answer_deadline,
            exit_grace: Duration::from_millis(300),
            drain_grace: Duration::from_millis(300),
        },
        ..ClaudeQuotaProbe::default()
    }
}

fn plain(program: PathBuf) -> ClaudeQuotaProbe {
    let mut probe = phased(program, ROOMY);
    probe.policy.phased = Arc::new(|| false);
    probe
}

/// What the cache does around a probe: the probe's own deadline when it names
/// one, the cache default otherwise.
async fn under_cache_deadline(probe: &ClaudeQuotaProbe, cache_default: Duration) -> Option<DriverQuotaOutcome> {
    tokio::time::timeout(probe.timeout().unwrap_or(cache_default), probe.probe())
        .await
        .ok()
}

fn used_percent(outcome: &DriverQuotaOutcome) -> f64 {
    match outcome {
        DriverQuotaOutcome::Reading(reading) => reading.used_percent,
        other => panic!("expected a reading, got {other:?}"),
    }
}

fn failure(outcome: &DriverQuotaOutcome) -> (DriverQuotaFailureKind, &str) {
    match outcome {
        DriverQuotaOutcome::Unavailable { kind, reason } => (*kind, reason),
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[tokio::test]
async fn a_prompt_answer_is_a_reading() {
    let dir = FixtureDir::new();
    let program = dir.script(&format!("printf '%s\\n' '{}'", envelope(31)));
    let outcome = phased(program, ROOMY).probe().await;
    assert_eq!(used_percent(&outcome), 31.0);
}

#[tokio::test]
async fn a_slow_answer_inside_the_deadline_is_a_reading() {
    let dir = FixtureDir::new();
    let program = dir.script(&format!("sleep 1\nprintf '%s\\n' '{}'", envelope(52)));
    let started = Instant::now();
    let outcome = phased(program, ROOMY).probe().await;
    assert_eq!(used_percent(&outcome), 52.0);
    assert!(started.elapsed() >= Duration::from_secs(1), "the stub really was slow");
}

#[tokio::test]
async fn an_unresponsive_cli_times_out_naming_the_phase_and_leaves_nothing_running() {
    let dir = FixtureDir::new();
    let pid = dir.0.join("descendant");
    let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
    let probe = phased(program, SHORT);
    let started = Instant::now();
    let task = tokio::spawn(async move { probe.probe().await });
    wait_for_pid_file(&pid).await;
    let outcome = task.await.unwrap();
    assert_eq!(
        failure(&outcome),
        (
            DriverQuotaFailureKind::Timeout,
            "no answer within 3s: claude started but printed nothing"
        ),
        "a silent CLI is a timeout, never an exhausted or empty reading",
    );
    assert!(started.elapsed() >= SHORT, "the deadline was not cut short");
    assert!(started.elapsed() < SHORT + Duration::from_secs(10));
    assert_gone(&pid).await;
}

#[tokio::test]
async fn an_answer_that_stops_partway_times_out_as_incomplete() {
    let dir = FixtureDir::new();
    let program = dir.script(r#"printf '%s' '{"is_error":false,"result":"Current week (all mod'; sleep 60"#);
    let outcome = phased(program, SHORT).probe().await;
    assert_eq!(
        failure(&outcome),
        (
            DriverQuotaFailureKind::Timeout,
            "no answer within 3s: claude printed output but no complete answer"
        ),
    );
}

/// The CLI answers at once and then neither it nor its descendant finishes —
/// the shape of a slow shutdown. The answer is the reading; the plain run
/// discards that same answer when its deadline passes.
#[tokio::test]
async fn an_answer_followed_by_a_cli_that_will_not_exit_is_still_a_reading() {
    let dir = FixtureDir::new();
    let pid = dir.0.join("descendant");
    let body = format!(
        "printf '%s\\n' '{}'\nsleep 8 & echo $! > '{}'; wait",
        envelope(31),
        pid.display()
    );
    let program = dir.script(&body);

    let started = Instant::now();
    let outcome = phased(program.clone(), ROOMY).probe().await;
    assert_eq!(used_percent(&outcome), 31.0);
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "the reading must not wait for the lingering CLI: {:?}",
        started.elapsed()
    );
    assert_gone(&pid).await;

    let discarded = under_cache_deadline(&plain(program), SHORT).await;
    assert!(discarded.is_none(), "the plain run waits for the exit: {discarded:?}");
}

/// The CLI exits cleanly but a descendant inherited its output pipes and
/// keeps them open. The CLI's own exit status and output decide the outcome.
#[tokio::test]
async fn a_descendant_holding_the_output_open_does_not_hide_the_result() {
    let dir = FixtureDir::new();
    let pid = dir.0.join("descendant");
    let program = dir.script(&format!(
        "printf '%s\\n' '{}'\nsleep 60 & echo $! > '{}'",
        envelope(64),
        pid.display()
    ));
    let outcome = phased(program, ROOMY).probe().await;
    assert_eq!(used_percent(&outcome), 64.0);
    assert_gone(&pid).await;

    let pid = dir.0.join("failing-descendant");
    let program = dir.script(&format!(
        "echo 'Please run /login' >&2\nsleep 60 & echo $! > '{}'\nexit 1",
        pid.display()
    ));
    let outcome = phased(program, ROOMY).probe().await;
    assert_eq!(failure(&outcome).0, DriverQuotaFailureKind::NotAuthenticated);
    assert_gone(&pid).await;
}

#[tokio::test]
async fn a_successful_cli_leaves_no_descendant_with_redirected_output_running() {
    let dir = FixtureDir::new();
    let pid = dir.0.join("descendant");
    let program = dir.script(&format!(
        "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'\nprintf '%s\\n' '{}'",
        pid.display(),
        envelope(64)
    ));
    let outcome = phased(program, ROOMY).probe().await;
    assert_eq!(used_percent(&outcome), 64.0);
    assert_gone(&pid).await;
}

#[tokio::test]
async fn genuine_failures_keep_their_kind_in_both_switch_positions() {
    let dir = FixtureDir::new();
    let signed_out = dir.script("echo 'Invalid API key · Please run /login' >&2; exit 1");
    let broken = dir.script("echo 'boom' >&2; echo 'second line' >&2; exit 3");
    let error_envelope = dir.script(r#"printf '%s\n' '{"is_error":true,"result":"something went wrong"}'"#);
    let no_windows = dir.script(
        r#"printf '%s\n' '{"is_error":false,"result":"You are currently using your subscription to power your Claude Code usage"}'"#,
    );
    let signed_out_report =
        dir.script(r#"printf '%s\n' '{"is_error":false,"result":"You are not logged in. Run /login."}'"#);
    let builds: [fn(PathBuf) -> ClaudeQuotaProbe; 2] = [|program| phased(program, ROOMY), plain];
    for build in builds {
        let outcome = build(signed_out.clone()).probe().await;
        assert_eq!(failure(&outcome).0, DriverQuotaFailureKind::NotAuthenticated);

        let outcome = build(broken.clone()).probe().await;
        assert_eq!(
            failure(&outcome),
            (
                DriverQuotaFailureKind::ProbeFailed,
                "`claude -p /usage` exited non-zero: boom"
            ),
        );

        let outcome = build(error_envelope.clone()).probe().await;
        assert_eq!(failure(&outcome).0, DriverQuotaFailureKind::ProbeFailed);

        // The CLI's answer when its own usage request fails: no figures.
        let outcome = build(no_windows.clone()).probe().await;
        assert_eq!(failure(&outcome).0, DriverQuotaFailureKind::Unparseable);

        let outcome = build(signed_out_report.clone()).probe().await;
        assert_eq!(failure(&outcome).0, DriverQuotaFailureKind::NotAuthenticated);

        let outcome = build(dir.0.join("missing")).probe().await;
        assert_eq!(failure(&outcome).0, DriverQuotaFailureKind::NotInstalled);
    }
}

/// An error envelope followed by a CLI that will not exit is the CLI's
/// reported error, not a reading and not a timeout.
#[tokio::test]
async fn an_error_answer_followed_by_a_lingering_cli_stays_an_error() {
    let dir = FixtureDir::new();
    let program = dir.script(r#"printf '%s\n' '{"is_error":true,"result":"something went wrong"}'; sleep 60"#);
    let outcome = phased(program, ROOMY).probe().await;
    assert_eq!(
        failure(&outcome),
        (
            DriverQuotaFailureKind::ProbeFailed,
            "Claude Code reported an error running /usage"
        ),
    );
}

/// A stub that, like the real CLI, runs a start-up hook to completion before
/// it answers unless hooks are disabled, and waits on an MCP server unless
/// only explicitly passed MCP configuration is allowed.
#[tokio::test]
async fn the_users_hooks_and_mcp_servers_are_kept_out_of_the_cold_start() {
    let dir = FixtureDir::new();
    let body = format!(
        "case \"$*\" in\n\
           *'\"disableAllHooks\":true'*) ;;\n\
           *) sleep 8 ;;\n\
         esac\n\
         case \" $* \" in\n\
           *' --strict-mcp-config '*) ;;\n\
           *) sleep 8 ;;\n\
         esac\n\
         case \"$*\" in\n\
           '-p /usage --output-format json'*) printf '%s\\n' '{}' ;;\n\
           *) echo 'not the usage command' >&2; exit 2 ;;\n\
         esac",
        envelope(31)
    );
    let program = dir.script(&body);

    let started = Instant::now();
    let outcome = phased(program.clone(), ROOMY).probe().await;
    assert_eq!(used_percent(&outcome), 31.0);
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());

    let stalled = under_cache_deadline(&plain(program), SHORT).await;
    assert!(stalled.is_none(), "the plain run pays for the hook: {stalled:?}");
}

#[tokio::test]
async fn dropping_the_probe_mid_run_stops_the_whole_process_group() {
    let dir = FixtureDir::new();
    let pid = dir.0.join("descendant");
    let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
    let probe = phased(program, ROOMY);
    let task = tokio::spawn(async move { probe.probe().await });
    wait_for_pid_file(&pid).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_gone(&pid).await;
}

/// The kill switch is read on every probe: turning it off restores the plain
/// run and the cache's own deadline, and turning it back on restores the
/// phased run, with no new probe object.
#[tokio::test]
async fn the_switch_changes_the_run_between_probes_without_a_restart() {
    let dir = FixtureDir::new();
    let program = dir.script(&format!("printf '%s\\n' '{}'\nsleep 8", envelope(31)));
    let enabled = Arc::new(AtomicBool::new(true));
    let mut probe = phased(program, ROOMY);
    probe.policy.phased = Arc::new({
        let enabled = enabled.clone();
        move || enabled.load(Ordering::SeqCst)
    });

    assert_eq!(probe.timeout(), Some(ROOMY + CLEANUP_BACKSTOP));
    let outcome = under_cache_deadline(&probe, SHORT).await.expect("phased run answers");
    assert_eq!(used_percent(&outcome), 31.0);

    enabled.store(false, Ordering::SeqCst);
    assert_eq!(probe.timeout(), None, "the plain run uses the cache's deadline");
    assert!(under_cache_deadline(&probe, SHORT).await.is_none());

    enabled.store(true, Ordering::SeqCst);
    let outcome = under_cache_deadline(&probe, SHORT).await.expect("phased run answers");
    assert_eq!(used_percent(&outcome), 31.0);
}

/// Credit observations a provider would return, with a different amount of
/// headroom each time so a reused observation is distinguishable.
fn counting_credit_reader() -> CreditReader {
    let reads = Arc::new(AtomicU64::new(0));
    Arc::new(move || {
        let read = reads.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            credits::parse_usage_credits(&serde_json::json!({"extra_usage": {
                "is_enabled": true, "monthly_limit": 500_000, "used_credits": 100_000 * read,
                "currency": "USD", "decimal_places": 2, "disabled_reason": null,
                "user_disabled": false, "spend_limit_reached": false, "credits_can_pay": "yes",
                "daily": null, "weekly": null
            }}))
        })
    })
}

fn headroom_cents(entry: &DriverQuotaEntry) -> Option<u64> {
    match &entry.outcome {
        DriverQuotaOutcome::Reading(reading) => reading.credits?.claude?.remaining_usd_cents,
        DriverQuotaOutcome::Unavailable { .. } => None,
    }
}

/// Three cycles through the cache against one probe: a reading, then a CLI
/// that never answers, then a recovered CLI. The failed cycle reports the
/// timeout rather than the earlier reading, leaves no process behind, and the
/// recovery carries quota and credit figures read in that cycle.
#[tokio::test]
async fn a_timed_out_cycle_reports_the_timeout_and_the_next_cycle_reads_fresh_quota_and_credits() {
    let dir = FixtureDir::new();
    let pid = dir.0.join("descendant");
    let calls = dir.0.join("calls");
    let body = format!(
        "echo run >> '{calls}'\n\
         case $(wc -l < '{calls}' | tr -d ' ') in\n\
           1) printf '%s\\n' '{first}' ;;\n\
           2) sleep 60 & echo $! > '{pid}'; wait ;;\n\
           *) printf '%s\\n' '{third}' ;;\n\
         esac",
        calls = calls.display(),
        pid = pid.display(),
        first = envelope(31),
        third = envelope(47),
    );
    let mut probe = phased(dir.script(&body), SHORT);
    probe.policy.credits = Arc::new(|| true);
    probe.credit_reader = counting_credit_reader();
    let cache = QuotaCache::new(vec![Arc::new(probe)]).with_policy(Duration::ZERO, Duration::ZERO, ROOMY);
    let claude = |snapshot: boss_protocol::DriverQuotaSnapshot| {
        snapshot
            .entries
            .into_iter()
            .find(|entry| entry.driver == "claude")
            .expect("claude entry present")
    };

    let first = claude(cache.snapshot(false).await);
    assert_eq!(used_percent(&first.outcome), 31.0);
    assert_eq!(headroom_cents(&first), Some(400_000));

    let second = claude(cache.snapshot(false).await);
    assert_eq!(
        failure(&second.outcome),
        (
            DriverQuotaFailureKind::Timeout,
            "no answer within 3s: claude started but printed nothing"
        ),
        "the earlier reading must not be served in place of the failed check",
    );
    assert_eq!(
        headroom_cents(&second),
        None,
        "a failed check carries no credit capacity"
    );
    assert_eq!(
        claude(cache.cached_snapshot()).outcome,
        second.outcome,
        "the cached entry is the failure too"
    );
    assert_gone(&pid).await;

    let third = claude(cache.snapshot(false).await);
    assert_eq!(used_percent(&third.outcome), 47.0);
    assert_eq!(
        headroom_cents(&third),
        Some(200_000),
        "credits were read again, not reused"
    );
    assert!(third.observed_at_epoch_s >= second.observed_at_epoch_s);
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 3);
}

/// The credit source hangs while the stub CLI answers at once. The reading
/// comes back inside the probe's deadline with credits marked unreadable.
#[tokio::test]
async fn a_stuck_credit_read_does_not_cost_a_landed_plan_reading() {
    let dir = FixtureDir::new();
    let program = dir.script(&format!("printf '%s\\n' '{}'", envelope(31)));
    let mut probe = phased(program, SHORT);
    probe.policy.credits = Arc::new(|| true);
    probe.credit_reader = Arc::new(|| Box::pin(std::future::pending()));

    let outcome = under_cache_deadline(&probe, SHORT)
        .await
        .expect("the credit wait must end inside the probe's own deadline");
    let DriverQuotaOutcome::Reading(reading) = outcome else {
        panic!("retain the plan reading: {outcome:?}")
    };
    assert_eq!(reading.used_percent, 31.0);
    let credits = reading.credits.expect("a failed credit read is still an observation");
    assert!(
        !credits.claude_available(),
        "an unanswered credit read grants no capacity"
    );
}

#[tokio::test]
async fn credential_recovery_uses_the_same_probe_deadline_as_quota_refresh() {
    let dir = FixtureDir::new();
    let program = dir.script(&format!("sleep 1\nprintf '%s\\n' '{}'", envelope(31)));
    let probe = phased(program, ROOMY);
    let cache =
        QuotaCache::new(vec![Arc::new(probe)]).with_policy(Duration::ZERO, Duration::ZERO, Duration::from_millis(100));
    assert!(
        cache.probe_credentials("claude").await,
        "credential recovery must honor the probe's deadline, including cleanup"
    );
}
