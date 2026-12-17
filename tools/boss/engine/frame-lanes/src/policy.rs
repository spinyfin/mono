//! Which replies may overtake ordered traffic.

use boss_protocol::FrontendEvent;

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
/// - It is small by nature. An overtaking frame is written whole, so a large
///   one would delay the others. Transcripts and diffs stay ordered for this
///   reason.
///
/// Overtaking replies keep their order relative to one another. A kind must
/// therefore be wholly in or wholly out: letting only the small instances of a
/// kind overtake would let a newer small one pass an older large one.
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
}
