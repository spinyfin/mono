//! Runs in a separate OS process; no supervisor executor or thread is needed.
use std::time::Duration;

use anyhow::{Result, ensure};
use workspace_procs::{OwnedProcess, Ownership, Signal, SystemWorkspaceProcessTable, WorkspaceProcessTable};

use crate::Host;
use crate::ownership::{DEADLINE_GRACE_MS, Identity, Journal, Liveness, Phase, Record, Step, liveness, now_ms};

/// How many times interrupted cleanup is restarted with a fresh budget before
/// the job is left for an operator.
pub const MAX_CLEANUP_RETRIES: u32 = 2;

/// Whether a supervisor that is still alive has overrun its bounds.
pub fn overdue(record: &Record, heartbeat_grace_ms: u64, now: u64) -> bool {
    record.cleanup_deadline_ms.map_or_else(
        || record.expired(now, heartbeat_grace_ms, DEADLINE_GRACE_MS),
        |deadline| now >= deadline.saturating_add(DEADLINE_GRACE_MS),
    )
}

/// Terminate the recorded process. A PID since reused is left alone: the
/// recorded process has already exited.
pub fn stop_identity(table: &dyn WorkspaceProcessTable, identity: &Identity) -> Result<()> {
    let Liveness::Alive(live) = liveness(table, identity)? else {
        return Ok(());
    };
    let owned = vec![OwnedProcess {
        process: live,
        ownership: Ownership::Descendant { root: identity.pid },
    }];
    workspace_procs::signal_owned(table, &owned, Signal::Term);
    workspace_procs::wait_for_exit(table, &owned, Duration::from_secs(2));
    workspace_procs::signal_owned(table, &owned, Signal::Kill);
    workspace_procs::wait_for_exit(table, &owned, Duration::from_secs(2));
    ensure!(
        !matches!(liveness(table, identity)?, Liveness::Alive(_)),
        "supervisor termination could not be verified"
    );
    Ok(())
}

/// One pass is useful both to a launchd-restarted host watchdog and a run-once
/// diagnostic. Cleanup left behind by a dead supervisor gets a bounded number of
/// fresh attempts; a live supervisor that overruns cleanup is quarantined.
pub fn tick(host: &mut impl Host, journal: &Journal, heartbeat_grace_ms: u64) -> Result<bool> {
    tick_at(host, journal, heartbeat_grace_ms, now_ms())
}

/// Evaluate admission using `now` for the overdue checks (the initial one and the
/// re-check before taking the lock). The cleanup deadline check on the record
/// reloaded under the lock still reads the real clock.
pub fn tick_at(host: &mut impl Host, journal: &Journal, heartbeat_grace_ms: u64, now: u64) -> Result<bool> {
    if journal.root.join("quarantine.json").try_exists()? {
        return Ok(true);
    }
    let result = tick_inner(host, journal, heartbeat_grace_ms, now);
    if let Err(error) = &result {
        // Do not overwrite a live supervisor's journal without its lock. An
        // independent quarantine marker closes admission even when inspection
        // or lock acquisition itself is the step we cannot verify.
        crate::ownership::durable_write(
            &journal.root.join("quarantine.json"),
            &serde_json::to_vec(&format!("{error:#}"))?,
        )?;
    }
    result
}

fn tick_inner(host: &mut impl Host, journal: &Journal, heartbeat_grace_ms: u64, now: u64) -> Result<bool> {
    let mut record = journal.load()?;
    if matches!(record.phase, Phase::Complete | Phase::Quarantined) {
        return Ok(true);
    }
    let table = SystemWorkspaceProcessTable;
    let supervisor = liveness(&table, &record.supervisor)?;
    let supervisor_alive = matches!(supervisor, Liveness::Alive(_));
    if supervisor_alive && !overdue(&record, heartbeat_grace_ms, now) {
        return Ok(false);
    }
    if supervisor_alive {
        let current = journal.load()?;
        if current.supervisor != record.supervisor
            || matches!(current.phase, Phase::Complete | Phase::Quarantined)
            || !overdue(&current, heartbeat_grace_ms, now)
        {
            return Ok(false);
        }
        stop_identity(&table, &record.supervisor)?;
    }
    let Some(_lock) = journal.try_lock()? else {
        return Ok(false);
    };
    record = journal.load()?;
    if matches!(record.phase, Phase::Complete | Phase::Quarantined) {
        return Ok(true);
    }
    // Judge the record as reloaded under the lock: ownership may have moved.
    if liveness(&table, &record.supervisor)? == Liveness::Reused && !record.reused_pids.contains(&record.supervisor) {
        record.reused_pids.push(record.supervisor.clone());
    }
    if record.cleanup_deadline_ms.is_some_and(|deadline| now_ms() >= deadline) {
        // `supervisor_alive` here means this watchdog had to kill it.
        if supervisor_alive || record.cleanup_retries >= MAX_CLEANUP_RETRIES {
            crate::cleanup::reap_recorded(&table, &record);
            journal.quarantine(&mut record, &anyhow::anyhow!("cleanup exceeded its absolute deadline"))?;
            return Ok(true);
        }
        record.cleanup_retries += 1;
        record.cleanup_deadline_ms = None;
    }
    record.supervisor = Identity::from(&table.snapshot(table.own_pid())?);
    record
        .failure
        .get_or_insert("supervisor stopped or deadline expired".into());
    // Saved with the takeover, so another watchdog does not see an expired
    // record owned by this live process.
    record.mark(Step::Recovering);
    record.start_cleanup_clock();
    journal.save(&record)?;
    crate::cleanup::cleanup(host, journal, &mut record)?;
    Ok(true)
}

pub fn watch(host: &mut impl Host, journal: &Journal) -> Result<()> {
    while !tick(host, journal, 30_000)? {
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}
