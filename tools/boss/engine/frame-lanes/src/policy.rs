//! Which replies may overtake ordered traffic.

use std::collections::HashSet;
use std::io;
use std::mem::{Discriminant, discriminant};

use boss_protocol::FrontendEvent;
use serde::Serialize;

/// The most an overtaking frame may hold. It is written whole, so this bounds
/// how long one delays the frames behind it: under half a second at
/// 2,400 KB/s.
pub const MAX_OVERTAKING_BYTES: usize = 1024 * 1024;

/// Whether the JSON of `frame` is at most [`MAX_OVERTAKING_BYTES`]. Stops
/// encoding as soon as it is not.
pub fn fits_whole(frame: &impl Serialize) -> bool {
    struct Budget(usize);
    impl io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("over the overtaking bound"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(MAX_OVERTAKING_BYTES), frame).is_ok()
}

/// One session's record of which reply kinds still overtake.
///
/// Most allowlisted kinds have no size cap of their own: a history grows with
/// its item's age. The first reply of a kind that is too large to write whole
/// takes the whole kind back to the ordered lane for the rest of the session,
/// so no later reply of that kind can pass it.
#[derive(Debug, Default)]
pub struct OvertakingGate {
    oversize: HashSet<Discriminant<FrontendEvent>>,
}

impl OvertakingGate {
    /// Whether this correlated reply overtakes. `fits` is [`fits_whole`] of
    /// its frame.
    pub fn admit(&mut self, reply: &FrontendEvent, fits: bool) -> bool {
        if !may_overtake(reply) {
            return false;
        }
        if !fits {
            self.oversize.insert(discriminant(reply));
        }
        !self.oversize.contains(&discriminant(reply))
    }
}

/// Whether a *correlated* reply of this kind may reach the app ahead of
/// boards, invalidations and other replies queued before it.
///
/// This is an allowlist on purpose: a kind nobody has thought about stays in
/// order. A kind belongs here only if all of these hold.
///
/// - The app applies it to a view that this reply alone describes, matched by
///   request id or by the id of the thing being viewed. Boards, live worker
///   state, settings and flags are also changed by pushes, so an overtaking
///   reply could be overwritten by an older push that arrives after it.
/// - It does not acknowledge a mutation whose effects also arrive in a board
///   or an invalidation.
/// - It is usually small. An overtaking frame is written whole, so a large
///   one would delay the others. Transcripts and diffs stay ordered for this
///   reason, and [`OvertakingGate`] catches the rare large instance of a
///   listed kind.
///
/// Overtaking replies keep their order relative to one another. A kind must
/// therefore never return to overtaking once one of it has been ordered:
/// letting each small instance overtake would let a newer small one pass an
/// older large one.
pub fn may_overtake(reply: &FrontendEvent) -> bool {
    use FrontendEvent as E;
    matches!(
        reply,
        // A failed request has nothing to wait for.
        E::Error { .. }
            | E::WorkError { .. }
            // One item's details.
            | E::WorkItemResult { .. }
            | E::WorkItemHistory { .. }
            | E::WorkItemCostReport { .. }
            | E::AttachmentsList { .. }
            | E::TaskRuntimeResult { .. }
            | E::ExecutionsList { .. }
            | E::ExecutionResult { .. }
            | E::ExecutionLabelsResolved { .. }
            | E::ExecutionTranscriptUnavailable { .. }
            | E::RunsList { .. }
            | E::RunResult { .. }
            // Terminals and panes. Progress and ready frames answer the same
            // request, so they move together.
            | E::ReviewTerminalProgress { .. }
            | E::ReviewTerminalReady { .. }
            | E::LiveWorkspaceTerminalReady { .. }
            | E::HostedPaneStatusList { .. }
            | E::TmuxWorkerStatusesList { .. }
            | E::ProbeStatusResult { .. }
            // Documents and guides.
            | E::ReviewGuideSummary { .. }
            | E::ProjectDesignDocResolved { .. }
            // Engine diagnostics.
            | E::EngineVersionResult { .. }
            | E::MetricsListLiveResult { .. }
            | E::MetricsShowLiveResult { .. }
            | E::WorkerPoolSummaryResult { .. }
            | E::WorkspacePoolSummaryResult { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_overtake_but_state_carrying_events_do_not() {
        assert!(may_overtake(&FrontendEvent::Error { message: "no".into() }));
        assert!(!may_overtake(&FrontendEvent::Hello { session_id: "s".into() }));
        assert!(!may_overtake(&FrontendEvent::FeatureFlagsList {
            flags: vec![],
            experiments: vec![],
        }));
    }

    #[test]
    fn an_oversize_reply_takes_only_its_own_kind_out_of_the_overtaking_lane() {
        let small = FrontendEvent::Error { message: "no".into() };
        let large = FrontendEvent::Error {
            message: "x".repeat(MAX_OVERTAKING_BYTES),
        };
        let other = FrontendEvent::WorkError { message: "no".into() };
        let mut gate = OvertakingGate::default();
        assert!(gate.admit(&small, fits_whole(&small)));
        assert!(!gate.admit(&large, fits_whole(&large)));
        assert!(!gate.admit(&small, fits_whole(&small)));
        assert!(gate.admit(&other, fits_whole(&other)));
    }
}
