import Foundation

/// The step the engine offers the person in the merge popover. The raw
/// values are the engine's `MERGE_POPOVER_ACTION_*` strings; a work-db test
/// reads this file so the two lists cannot drift.
enum WorkMergePopoverAction: String, CaseIterable {
    case startReview = "start_review"
    case requestMerge = "request_merge"
    case openPullRequest = "open_pull_request"
    case openRevision = "open_revision"
    case readReviewFindings = "read_review_findings"
    case unpark = "unpark"
    case unparkProject = "unpark_project"
    case resumeDispatch = "resume_dispatch"

    /// Label of the popover button. The pull request is opened by the link
    /// the popover already carries, so that step adds no second control.
    var buttonTitle: String? {
        buttonTitle(retryConflictFix: false)
    }

    /// Label of the popover button, using the engine's explicit
    /// `retryConflictFix` flag when merge retries a failed or paused conflict fix.
    func buttonTitle(retryConflictFix: Bool) -> String? {
        switch self {
        case .startReview: "Start AI review"
        case .requestMerge:
            retryConflictFix ? "Merge (retries the conflict fix)" : "Request merge"
        case .openPullRequest: nil
        case .openRevision: "Show revisions"
        case .readReviewFindings: "Read findings"
        case .unpark: "Unpark"
        case .unparkProject: "Unpark project"
        case .resumeDispatch: "Resume dispatch"
        }
    }
}

/// What a card can do for each offered step. A step the card cannot serve
/// has no handler, and the popover shows no button for it.
struct WorkMergeActionHandlers {
    /// Work item named in the merge-request diagnostics log.
    var workItemID: String? = nil
    /// Admits current-head AI review through the explicit review path.
    var startReview: (() -> Void)? = nil
    /// Sends the merge request, after the person confirms it.
    var requestMerge: (() -> Void)? = nil
    /// Sends the merge request with the signoff captured when confirmation opened.
    var requestMergeWithConsent: ((WorkDesignPlanSignoff?) -> Void)? = nil
    /// Design plan signoff shown and captured by the inline merge confirmation.
    var designPlanSignoff: WorkDesignPlanSignoff? = nil
    /// Records that the confirmation is on screen, before it is answered.
    var willConfirmMergeRequest: (() -> Void)? = nil
    var openRevision: (() -> Void)? = nil
    /// Opens the conflict-fix revision the engine named on merge status
    /// (`runningRevisionID`), not the highest-sequence open descendant.
    var openRunningRevision: (() -> Void)? = nil
    var readReviewFindings: (() -> Void)? = nil
    var unpark: (() -> Void)? = nil
    var unparkProject: (() -> Void)? = nil
    var resumeDispatch: (() -> Void)? = nil

    func handler(for action: WorkMergePopoverAction) -> (() -> Void)? {
        switch action {
        case .startReview: startReview
        case .requestMerge: requestMerge
        case .openPullRequest: nil
        case .openRevision: openRevision
        case .readReviewFindings: readReviewFindings
        case .unpark: unpark
        case .unparkProject: unparkProject
        case .resumeDispatch: resumeDispatch
        }
    }

    /// The same handlers, each running `first` before its own work.
    /// Starting AI review is left unwrapped: its pending label and inline
    /// error live only inside the merge popover, so dismissing first would
    /// hide both. The AI-review popover's Start review control stays open
    /// for the same reason. Other fields (including `designPlanSignoff`)
    /// are copied so a later member cannot be dropped by this wrapper.
    func preceded(by first: @escaping () -> Void) -> Self {
        func wrap(_ action: (() -> Void)?) -> (() -> Void)? {
            action.map { action in { first(); action() } }
        }
        func wrapConsent(
            _ action: ((WorkDesignPlanSignoff?) -> Void)?
        ) -> ((WorkDesignPlanSignoff?) -> Void)? {
            action.map { action in { captured in first(); action(captured) } }
        }
        var copy = self
        copy.requestMerge = wrap(requestMerge)
        copy.requestMergeWithConsent = wrapConsent(requestMergeWithConsent)
        copy.openRevision = wrap(openRevision)
        copy.openRunningRevision = wrap(openRunningRevision)
        copy.readReviewFindings = wrap(readReviewFindings)
        copy.unpark = wrap(unpark)
        copy.unparkProject = wrap(unparkProject)
        copy.resumeDispatch = wrap(resumeDispatch)
        return copy
    }
}
