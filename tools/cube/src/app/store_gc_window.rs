//! Finding the instant at which a pass may rewrite a busy store's operation
//! log.
//!
//! The rewrite is only safe to publish at an instant when no `jj` process is
//! working on the store and the head it was prepared from is still the
//! store's head. A busy store rarely offers both for the minutes a
//! preparation takes, so the pass never asks for that: it prepares while the
//! store is in use, and whenever it finds the head has moved it brings the
//! prepared rewrite up to the new head (jj rewrites operations to the same
//! ids every time, so only the new ones are written) and looks again. What
//! has to hold still is one catch-up and the publication that follows, not a
//! whole preparation.
//!
//! Nothing here excludes other commands for longer than the previous design
//! did: a catch-up holds the maintenance gate shared, like any reader, and
//! only the final check and the publication hold it exclusively.
use super::*;

use crate::app::store_gc_quiet::{LeaseHold, StoreQuiet};

/// How long before a lease hold's deadline a catch-up must be expected to
/// finish for it to be started: the quiet check and the publication follow.
const HOLD_PUBLISH_MARGIN: Duration = Duration::from_secs(5);

/// One pass's search for its window.
#[derive(bon::Builder)]
pub(super) struct Window<'a> {
    pub(super) runner: &'a dyn CommandRunner,
    pub(super) database_path: Option<&'a Path>,
    pub(super) record: &'a RepoRecord,
    pub(super) source: &'a Path,
    pub(super) quiet: &'a StoreQuiet<'a>,
    pub(super) cut: &'a str,
    pub(super) exclusive_timeout: Duration,
    /// How many times the prepared rewrite was brought up to a newer head.
    #[builder(default)]
    pub(super) catch_ups: u32,
    /// Whether the store's head moved while the pass was looking.
    #[builder(default)]
    pub(super) head_moved: bool,
}

/// The bounds on one search: `attempt` restarts whenever a catch-up finishes,
/// `overall` never does.
pub(super) struct Bounds<'a> {
    pub(super) attempt: Duration,
    pub(super) overall: Duration,
    /// Set while leases are held: the search ends with the hold, and no
    /// catch-up is started that the hold would not outlast.
    pub(super) hold: Option<&'a LeaseHold>,
}

impl Window<'_> {
    /// Look for the window. `Some` is the exclusive gate, held at an instant
    /// when the store was quiet and `staged`, if any, was current; `None`
    /// when the bounds ran out first.
    pub(super) fn seek(
        &mut self,
        staged: &mut Option<Option<rewrite::PreparedRewrite>>,
        bounds: &Bounds<'_>,
    ) -> Result<Option<JjGate>> {
        let started = Instant::now();
        let mut attempt_started = Instant::now();
        let mut first = true;
        loop {
            let left = |attempt_started: Instant| {
                let left = bounds
                    .attempt
                    .saturating_sub(attempt_started.elapsed())
                    .min(bounds.overall.saturating_sub(started.elapsed()));
                bounds.hold.map_or(left, |hold| left.min(hold.remaining()))
            };
            let remaining = left(attempt_started);
            // The store is looked at once however small the bounds are.
            if (remaining.is_zero() && !first) || !self.quiet.wait(remaining, QUIESCENCE_POLL) {
                return Ok(None);
            }
            first = false;
            let Some(candidate) = jj_maintenance_gate(self.database_path, left(attempt_started))? else {
                continue;
            };
            reconcile_quarantine(self.runner, &candidate, self.record, self.source)?;
            if staged.is_some() {
                // Edits the primary working copy gained since the preparation
                // become an operation here, which the staleness check below
                // then sees. This can take seconds on a large store, so it
                // precedes the quiet probe: no jj process may start
                // unobserved between that probe and publication.
                rewrite::snapshot_primary(self.runner, self.source, self.exclusive_timeout)?;
            }
            if !self.quiet.is_quiet() {
                continue;
            }
            let stale = match staged {
                Some(Some(prepared)) => !prepared.is_current(self.source)?,
                Some(None) => true,
                None => false,
            };
            if !stale {
                return Ok(Some(candidate));
            }
            // Readers are let back in for the catch-up.
            drop(candidate);
            self.head_moved = true;
            if let (Some(hold), Some(Some(prepared))) = (bounds.hold, staged.as_ref())
                && hold.remaining() < prepared.rewrite_took() + HOLD_PUBLISH_MARGIN
            {
                // It would finish after the hold has gone, and a rewrite is
                // never cut short to fit: that leaves files nothing records.
                return Ok(None);
            }
            match self.catch_up(staged) {
                Ok(()) => {
                    self.catch_ups += 1;
                    attempt_started = Instant::now();
                }
                // Another repo's pass is publishing; it is brief.
                Err(CubeError::MaintenanceBusy) => std::thread::sleep(QUIESCENCE_POLL),
                Err(error) => return Err(error),
            }
        }
    }

    /// Bring `staged` up to the store's current head, preparing it for the
    /// first time when an earlier attempt found more than one head.
    fn catch_up(&mut self, staged: &mut Option<Option<rewrite::PreparedRewrite>>) -> Result<()> {
        match staged {
            Some(Some(prepared)) => {
                let _reader = JjGate::shared_for_database(self.database_path)?;
                // With more than one head nothing is rewritten; the snapshot
                // of the next attempt has jj merge them.
                prepared.catch_up(self.runner, self.source, MAINTENANCE_CMD_TIMEOUT)?;
            }
            Some(None) => {
                *staged = Some(rewrite::prepare_with_recovery(
                    self.runner,
                    self.database_path,
                    self.source,
                    self.cut,
                    true,
                )?);
            }
            None => {}
        }
        Ok(())
    }
}
