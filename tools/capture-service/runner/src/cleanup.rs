//! One ordered, restartable cleanup path for supervisor and watchdog.
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use workspace_procs::{Scope, SystemWorkspaceProcessTable, WorkspaceProcessTable};

use crate::command::Spec;
use crate::ownership::{CLEANUP_BUDGET_MS, Identity, Journal, Phase, Record, Step, now_ms};
use crate::{Host, NativeHost};

pub fn cleanup(host: &mut impl Host, journal: &Journal, record: &mut Record) -> Result<()> {
    if record.phase == Phase::Complete {
        return Ok(());
    }
    // Leaving quarantine is an explicit operator recovery: see `recover`.
    ensure!(
        record.phase != Phase::Quarantined,
        "host quarantined: {:?}",
        record.cleanup_failure
    );
    record.phase = Phase::Cleaning;
    record.mark(Step::Cleaning);
    record.start_cleanup_clock();
    let result = clean(host, journal, record);
    if let Err(error) = &result {
        reap_recorded(&SystemWorkspaceProcessTable, record);
        journal.quarantine(record, error)?;
    }
    result
}

/// Operator recovery of a quarantined job: run cleanup again under the job
/// lock. Admission stays closed unless cleanup is verified complete.
pub fn recover(host: &mut impl Host, journal: &Journal) -> Result<()> {
    let _lock = journal.lock()?;
    let mut record = journal.load()?;
    let marker = journal.root.join("quarantine.json");
    let marked = marker.try_exists()?;
    ensure!(marked || record.phase == Phase::Quarantined, "job is not quarantined");
    if record.phase != Phase::Complete {
        let table = SystemWorkspaceProcessTable;
        record.supervisor = Identity::from(&table.snapshot(table.own_pid())?);
        record.phase = Phase::Cleaning;
        record.cleanup_deadline_ms = Some(now_ms() + CLEANUP_BUDGET_MS);
        record.cleanup_retries = 0;
        journal.save(&record)?;
        cleanup(host, journal, &mut record)?;
    }
    if marked {
        fs::remove_file(marker)?;
        File::open(&journal.root)?.sync_all()?;
    }
    Ok(())
}

fn clean(host: &mut impl Host, journal: &Journal, record: &mut Record) -> Result<()> {
    journal.before(record, "stop owned processes")?;
    host.stop(journal, record)?;
    if record.lease_requested {
        journal.before(record, "reconcile lease owner")?;
        let leases = host.leases(journal, record)?;
        ensure!(leases.len() <= 1, "ambiguous owner: multiple leases");
        if let Some(lease) = leases.first() {
            if let Some(known) = &record.lease {
                ensure!(known == lease, "lease identity changed");
            }
            record.lease = Some(lease.clone());
        }
        // Setup failure may have released the lease but left descendants in
        // the recovered workspace; those paths still belong to this cleanup.
        journal.before(record, "stop recovered workspace occupants")?;
        host.stop(journal, record)?;
    }
    record.cleanup_progress.push("processes stopped".into());
    for bundle in record.bundles.clone() {
        journal.before(record, &format!("unregister {}", bundle.display()))?;
        host.unregister(journal, record, &bundle)?;
    }
    record.cleanup_progress.push("bundles unregistered".into());
    journal.before(record, "remove runtime state")?;
    host.remove_runtime(record)?;
    record.cleanup_progress.push("runtime removed".into());
    if let Some(lease) = record.lease.clone() {
        journal.before(record, "release exact lease")?;
        // A previous release may have succeeded before its reply was journaled.
        if host.leases(journal, record)?.contains(&lease) {
            host.release(journal, record, &lease)?;
        }
    }
    journal.before(record, "verify lease and survivor absence")?;
    host.verify(journal, record)?;
    record
        .cleanup_progress
        .push("lease and survivor absence verified".into());
    record.phase = Phase::Complete;
    record.mark(Step::Complete);
    record.pending.clear();
    journal.save(record)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Registration {
    pub path: PathBuf,
    pub identifier: Option<String>,
}

/// Parse bundle records from a LaunchServices dump. Records are separated by
/// lines of dashes. Paths are exact, with only the database unit suffix stripped.
pub fn registrations(dump: &str) -> Vec<Registration> {
    let mut registrations: Vec<Registration> = Vec::new();
    // Whether the last registration belongs to the current record.
    let mut open = false;
    for line in dump.lines().map(str::trim) {
        if line.len() >= 20 && line.bytes().all(|b| b == b'-') {
            open = false;
        } else if let Some(path) = line.strip_prefix("path:") {
            let path = strip_unit(path.trim());
            registrations.push(Registration {
                path: PathBuf::from(path.trim_end_matches('/')),
                identifier: None,
            });
            open = true;
        } else if let Some(identifier) = line.strip_prefix("identifier:")
            && let Some(current) = registrations.last_mut().filter(|_| open)
        {
            current.identifier.get_or_insert_with(|| identifier.trim().to_owned());
        }
    }
    registrations
}

fn strip_unit(value: &str) -> &str {
    value
        .rsplit_once(" (0x")
        .filter(|(_, suffix)| {
            suffix
                .strip_suffix(')')
                .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .map_or(value, |(value, _)| value)
}

/// Every registered path. Never match by bundle name or identifier: unrelated
/// builds can share both.
pub fn registration_paths(dump: &str) -> BTreeSet<PathBuf> {
    registrations(dump).into_iter().map(|r| r.path).collect()
}

/// One bounded TERM/KILL pass over recorded identities and their descendants,
/// replaying no external effect. Used when a job is about to be quarantined.
pub(crate) fn reap_recorded(table: &dyn WorkspaceProcessTable, record: &Record) {
    let scope = Scope {
        roots: record.processes.iter().map(|p| (p.pid, p.start_micros)).collect(),
        ..Scope::default()
    };
    match workspace_procs::reap(table, &scope, Duration::from_secs(2)) {
        Ok(report) if report.is_clean() => {}
        result => eprintln!("unverified process termination: {result:?}"),
    }
}

fn stop_native(journal: &Journal, record: &mut Record, table: &dyn WorkspaceProcessTable) -> Result<()> {
    // Exited identities are dropped; a reused PID is noted and never signalled.
    record.prune_exited(table);
    journal.save(record)?;
    for identity in &record.processes {
        crate::ownership::liveness(table, identity)?;
    }
    let report = workspace_procs::reap(table, &record.scope(), Duration::from_secs(2))?;
    ensure!(report.is_clean(), "unverified process cleanup: {report:?}");
    Ok(())
}

impl NativeHost {
    pub(crate) fn stop_processes(&self, journal: &Journal, record: &mut Record) -> Result<()> {
        for process in SystemWorkspaceProcessTable.list()? {
            if process
                .argv
                .iter()
                .any(|arg| Path::new(arg).starts_with(&record.runtime))
            {
                let identity = Identity::from(&process);
                if !record.processes.contains(&identity) {
                    record.processes.push(identity);
                }
            }
        }
        journal.save(record)?;
        // Direct exec creates no launchd job. These entries are reserved for
        // adapters which explicitly register a job before bootstrap.
        for label in record.launchd_labels.clone() {
            self.unload_label(journal, record, &label)?;
        }
        stop_native(journal, record, &SystemWorkspaceProcessTable)?;
        Ok(())
    }

    fn label_present(&self, journal: &Journal, record: &mut Record, target: &str) -> Result<bool> {
        let (domain, label) = target
            .rsplit_once('/')
            .ok_or_else(|| anyhow::anyhow!("invalid launchd target"))?;
        ensure!(
            domain.starts_with("gui/") && !label.is_empty(),
            "expected an exact GUI launchd target"
        );
        // A failed service lookup is absence only when its GUI domain remains
        // readable. This follows the fleet installer's print/bootout/readback.
        self.command(
            journal,
            record,
            Spec::new("/bin/launchctl", &journal.root, &["print", domain]),
        )?;
        let deadline = Self::deadline(record);
        let output = self.commands.output(
            journal,
            record,
            Spec::new("/bin/launchctl", &journal.root, &["print", target]),
            deadline,
        )?;
        if output.status.success() {
            return Ok(true);
        }
        let message = String::from_utf8_lossy(&output.stderr);
        ensure!(
            message.contains("Could not find service"),
            "unverified launchd lookup: {message}"
        );
        Ok(false)
    }

    fn unload_label(&self, journal: &Journal, record: &mut Record, label: &str) -> Result<()> {
        if !self.label_present(journal, record, label)? {
            return Ok(());
        }
        let deadline = Self::deadline(record);
        let result = self.commands.output(
            journal,
            record,
            Spec::new("/bin/launchctl", &journal.root, &["bootout", label]),
            deadline,
        )?;
        while self.label_present(journal, record, label)? {
            ensure!(
                result.status.success() && now_ms() < deadline,
                "launchd bootout unverified: {}",
                result.status
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    pub(crate) fn unregister_bundle(&self, journal: &Journal, record: &mut Record, bundle: &Path) -> Result<()> {
        let dump = Spec::new(&self.lsregister, &journal.root, &["-dump"]);
        let before = registrations(&self.command(journal, record, dump.clone())?);
        ensure!(
            !before.is_empty(),
            "LaunchServices dump contained no readable bundle records"
        );
        let canonical = fs::canonicalize(bundle).unwrap_or_else(|_| bundle.into());
        let target = |p: &PathBuf| p == bundle || p == &canonical || fs::canonicalize(p).is_ok_and(|p| p == canonical);
        if before.iter().any(|r| target(&r.path)) {
            self.command(
                journal,
                record,
                Spec::new(
                    &self.lsregister,
                    &journal.root,
                    &[
                        "-u",
                        canonical
                            .to_str()
                            .ok_or_else(|| anyhow::anyhow!("non-UTF8 bundle path"))?,
                    ],
                ),
            )?;
        }
        let after = registration_paths(&self.command(journal, record, dump)?);
        ensure!(
            !after.is_empty(),
            "LaunchServices readback contained no readable records"
        );
        ensure!(
            !after.iter().any(target),
            "bundle remains registered: {}",
            canonical.display()
        );
        // Only other copies of the staged bundle's identifier must survive:
        // the rest of the database changes for reasons unrelated to this job.
        let identifiers: BTreeSet<&str> = before
            .iter()
            .filter(|r| target(&r.path))
            .filter_map(|r| r.identifier.as_deref())
            .collect();
        ensure!(
            before
                .iter()
                .filter(|r| !target(&r.path) && r.identifier.as_deref().is_some_and(|i| identifiers.contains(i)))
                .all(|r| after.contains(&r.path)),
            "unrelated registration with the same identifier disappeared"
        );
        Ok(())
    }

    pub(crate) fn verify_clean(&self, journal: &Journal, record: &mut Record) -> Result<()> {
        ensure!(self.owner_leases(journal, record)?.is_empty(), "lease still present");
        for label in record.launchd_labels.clone() {
            ensure!(
                !self.label_present(journal, record, &label)?,
                "launchd job survived cleanup"
            );
        }
        ensure!(!record.runtime.try_exists()?, "runtime directory survived");
        if !record.bundles.is_empty() {
            let dump = self.command(journal, record, Spec::new(&self.lsregister, &journal.root, &["-dump"]))?;
            let paths = registration_paths(&dump);
            ensure!(
                !paths.is_empty(),
                "LaunchServices readback contained no readable records"
            );
            ensure!(
                record.bundles.iter().all(|p| !paths.contains(p)),
                "registration survived cleanup"
            );
        }
        let scan = workspace_procs::scan(&SystemWorkspaceProcessTable, &record.scope())?;
        ensure!(scan.is_clean(), "surviving or uninspectable processes: {scan:?}");
        Ok(())
    }
}
