//! Runs in a separate OS process; no supervisor executor or thread is needed.
use std::time::Duration;

use anyhow::{Result, ensure};
use workspace_procs::{OwnedProcess, Ownership, Signal, SystemWorkspaceProcessTable, WorkspaceProcessTable};

use crate::Host;
use crate::ownership::{Identity, Journal, Phase, now_ms};

pub fn stop_identity(table: &dyn WorkspaceProcessTable, identity: &Identity) -> Result<()> {
    let live = match table.snapshot(identity.pid) {
        Ok(live) => live,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) => {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        live.start_micros == identity.start_micros,
        "supervisor PID reused; refusing signal"
    );
    let owned = vec![OwnedProcess {
        process: live,
        ownership: Ownership::Descendant { root: identity.pid },
    }];
    workspace_procs::signal_owned(table, &owned, Signal::Term);
    workspace_procs::wait_for_exit(table, &owned, Duration::from_secs(2));
    workspace_procs::signal_owned(table, &owned, Signal::Kill);
    workspace_procs::wait_for_exit(table, &owned, Duration::from_secs(2));
    match table.snapshot(identity.pid) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) => {
            Ok(())
        }
        Err(error) => Err(error.into()),
        Ok(_) => anyhow::bail!("supervisor termination could not be verified"),
    }
}

/// One pass is useful both to a launchd-restarted host watchdog and a run-once
/// diagnostic. An expired cleanup is quarantined, never retried indefinitely.
pub fn tick(host: &mut impl Host, journal: &Journal, heartbeat_grace_ms: u64) -> Result<bool> {
    if journal.root.join("quarantine.json").try_exists()? {
        return Ok(true);
    }
    let result = tick_inner(host, journal, heartbeat_grace_ms);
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

fn tick_inner(host: &mut impl Host, journal: &Journal, heartbeat_grace_ms: u64) -> Result<bool> {
    let mut record = journal.load()?;
    if matches!(record.phase, Phase::Complete | Phase::Quarantined) {
        return Ok(true);
    }
    let table = SystemWorkspaceProcessTable;
    let supervisor_alive = match table.snapshot(record.supervisor.pid) {
        Ok(live) => {
            ensure!(
                live.start_micros == record.supervisor.start_micros,
                "supervisor identity was reused"
            );
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) => {
            false
        }
        Err(error) => return Err(error.into()),
    };
    let expired = record.cleanup_deadline_ms.map_or_else(
        || record.expired(now_ms(), heartbeat_grace_ms),
        |deadline| now_ms() >= deadline,
    );
    if supervisor_alive && !expired {
        return Ok(false);
    }
    if supervisor_alive {
        let current = journal.load()?;
        let still_expired = current.cleanup_deadline_ms.map_or_else(
            || current.expired(now_ms(), heartbeat_grace_ms),
            |deadline| now_ms() >= deadline,
        );
        if current.supervisor != record.supervisor
            || matches!(current.phase, Phase::Complete | Phase::Quarantined)
            || !still_expired
        {
            return Ok(false);
        }
        stop_identity(&table, &record.supervisor)?;
    }
    let Some(_lock) = journal.try_lock()? else {
        return Ok(false);
    };
    record = journal.load()?;
    if record.phase == Phase::Complete {
        return Ok(true);
    }
    if record.cleanup_deadline_ms.is_some_and(|deadline| now_ms() >= deadline) {
        journal.quarantine(&mut record, &anyhow::anyhow!("cleanup exceeded its absolute deadline"))?;
        return Ok(true);
    }
    record.supervisor = Identity::from(&table.snapshot(table.own_pid())?);
    record
        .failure
        .get_or_insert("supervisor stopped or deadline expired".into());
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
