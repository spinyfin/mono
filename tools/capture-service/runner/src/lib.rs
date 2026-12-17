//! Owned host lifecycle. Callers must hold the job lock throughout execution
//! or cleanup, and keep the host slot closed while any journal is incomplete.
pub mod admission;
pub mod build;
pub mod cleanup;
pub mod command;
pub mod cube;
pub mod driver;
pub mod job;
pub mod overlay;
pub mod ownership;
pub mod watchdog;

use std::path::PathBuf;

use anyhow::{Result, ensure};
use capture_protocol::plan::CapturePlan;
use ownership::{Journal, Lease, Phase, Record, now_ms};

/// Host effects are separated from the durable transitions so fault tests can
/// crash before or after an external effect without mocking journal storage.
pub trait Host {
    fn leases(&mut self, journal: &Journal, record: &mut Record) -> Result<Vec<Lease>>;
    fn acquire(&mut self, journal: &Journal, record: &mut Record) -> Result<Lease>;
    fn position(&mut self, journal: &Journal, record: &mut Record) -> Result<()>;
    fn build(&mut self, journal: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()>;
    fn capture(&mut self, journal: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()>;
    fn stop(&mut self, journal: &Journal, record: &mut Record) -> Result<()>;
    fn unregister(&mut self, journal: &Journal, record: &mut Record, bundle: &std::path::Path) -> Result<()>;
    fn remove_runtime(&mut self, record: &Record) -> Result<()>;
    fn release(&mut self, journal: &Journal, record: &mut Record, lease: &Lease) -> Result<()>;
    fn verify(&mut self, journal: &Journal, record: &mut Record) -> Result<()>;
}

pub struct BundleTools {
    pub unzip: PathBuf,
    pub ditto: PathBuf,
    pub codesign: PathBuf,
}

impl Default for BundleTools {
    fn default() -> Self {
        Self {
            unzip: "/usr/bin/unzip".into(),
            ditto: "/usr/bin/ditto".into(),
            codesign: "/usr/bin/codesign".into(),
        }
    }
}

pub struct NativeHost {
    pub commands: command::Commands,
    pub cube: PathBuf,
    pub bazel: PathBuf,
    pub jj: PathBuf,
    pub lsregister: PathBuf,
    pub bundle_tools: BundleTools,
    /// Absent on hosts that only run app-produced capture.
    pub window: Option<driver::WindowHelper>,
}

/// Advance a fresh job; after a supervisor crash use cleanup/reconciliation,
/// never replay a capture that could already have produced effects.
pub fn execute(host: &mut impl Host, journal: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()> {
    plan.validate()?;
    ensure!(
        record.phase == Phase::Preparing && !record.lease_requested,
        "job must be fresh"
    );
    journal.ensure_forward()?;
    record.enter(Phase::Preparing);
    record.lease_requested = true;
    journal.before(record, "acquire lease")?;
    let existing = host.leases(journal, record)?;
    ensure!(existing.len() <= 1, "multiple leases for one owner");
    record.lease = match existing.into_iter().next() {
        Some(lease) => Some(lease),
        None => Some(host.acquire(journal, record)?),
    };
    journal.ensure_forward()?;
    journal.before(record, "position pinned source")?;
    host.position(journal, record)?;
    journal.ensure_forward()?;
    record.enter(Phase::Building);
    journal.before(record, "build launch artifacts")?;
    host.build(journal, record, plan)?;
    journal.ensure_forward()?;
    record.enter(Phase::Capturing);
    journal.before(record, "capture states")?;
    host.capture(journal, record, plan)?;
    // A cancellation that lands after the last state still cancels the job.
    journal.ensure_forward()
}

/// Persist the original failure separately from any cleanup failure.
pub fn run(host: &mut impl Host, journal: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()> {
    let result = execute(host, journal, record, plan);
    if let Err(error) = &result {
        record.failure = Some(format!("{error:#}"));
        journal.save(record)?;
    }
    cleanup::cleanup(host, journal, record)?;
    result
}

impl NativeHost {
    pub(crate) fn deadline(record: &Record) -> u64 {
        record
            .cleanup_deadline_ms
            .unwrap_or(record.deadline_ms.min(record.phase_deadline_ms))
    }

    pub(crate) fn command(&self, journal: &Journal, record: &mut Record, spec: command::Spec) -> Result<String> {
        let deadline = Self::deadline(record);
        ensure!(now_ms() < deadline, "job deadline expired before effect");
        self.commands.run(journal, record, spec, deadline)
    }
}
