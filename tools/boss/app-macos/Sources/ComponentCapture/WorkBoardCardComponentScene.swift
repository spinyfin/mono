import SwiftUI

/// Real `WorkBoardCardItem` (the card with its board-level modifiers) for a
/// Review and a Done card carrying recorded provenance, and for Review cards
/// whose failing checks Boss is fixing with and without a queue rejection, and
/// for a project task whose PR is doc-only, without and with the doc link,
/// for a queued card held by the OpenRouter weekly limit,
/// and for a follow-up with an origin PR (blocked on a question, or with
/// its own PR).
@MainActor
enum WorkBoardCardComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-board-card",
        summary: "Kanban work card as mounted on the board",
        defaultSize: CGSize(width: 360, height: 220),
        states: [
            "review", "done", "fixing-checks", "queue-rejected-checks",
            "doc-only-no-link", "doc-only-doc-link",
            "followup-blocked-question", "followup-own-pr",
            "followup-popover-blocked", "followup-popover-own-pr",
            "openrouter-held",
        ],
        makeView: { context in AnyView(makeView(state: context.state)) }
    )

    private static func blockingState(for state: String?) -> WorkMergeBlockingState? {
        let kind: String
        let label: String
        switch state {
        case "fixing-checks": (kind, label) = (MergeBlockingKind.repairingChecks, "Fixing checks")
        case "queue-rejected-checks": (kind, label) = (MergeBlockingKind.queueRejectedCi, "Queue rejected: CI")
        default: return nil
        }
        return WorkMergeBlockingState(
            kind: kind, badgeLabel: label, statusLine: "Boss is repairing the failing checks",
            tooltip: "Boss is repairing the failing checks. Your merge request stands.", nextActor: "boss"
        )
    }

    private static func makeView(state: String?) -> some View {
        if state == "followup-popover-blocked" || state == "followup-popover-own-pr" {
            return AnyView(makeFollowupPopoverView(blocked: state == "followup-popover-blocked"))
        }
        if state == "followup-blocked-question" || state == "followup-own-pr" {
            return AnyView(makeFollowupView(state: state))
        }
        if state == "openrouter-held" {
            return AnyView(makeOpenRouterHeldView())
        }
        return AnyView(makeStandardView(state: state))
    }

    /// The engine writes the whole hold sentence, with an RFC 3339 reset
    /// time that the card localizes.
    private static func makeOpenRouterHeldView() -> some View {
        var task = WorkTask(
            id: "held-fixture", productID: "fixture", projectID: nil,
            kind: "chore", name: "Improve keyboard routing", description: "",
            status: "active", priority: "medium", ordinal: 0, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-29T12:00:00Z", updatedAt: "2026-12-29T12:00:00Z"
        )
        task.shortID = 42
        let reason = "OpenRouter weekly dollar limit reached "
            + "($10.40 / $10.00 in OpenRouter-reported usage; resets 2027-01-04T08:00:00Z)."
        var runtime = WorkTaskRuntime(
            workItemID: task.id, executionStatus: "ready", runStatus: nil, executionID: "execution",
            dispatchRetryAt: nil, dispatchWaitReason: "openrouter_budget", dispatchWaitSince: nil,
            dispatchWaitLabel: reason
        )
        runtime.queuedDisplay = QueuedDisplay(["text": "Queued — \(reason)"])
        var context = WorkCardSnapshotContext(column: .doing, projectName: "Boss")
        context.runtime = runtime
        context.liveStatus = WorkCardLiveStatus.resolve(task: task, column: .doing, runtime: runtime, liveState: nil)
        return WorkBoardCardItem(
            task: task, column: .doing, snapshot: WorkCardSnapshot.build(task: task, context: context),
            model: ComponentCaptureContext.makeDisconnectedModel(),
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .padding(20)
    }

    private static func makeFollowupTask(blocked: Bool) -> WorkTask {
        var task = WorkTask(
            id: "followup-fixture", productID: "fixture", projectID: nil,
            kind: "followup",
            name: "PR #5313 review: 1 finding(s)",
            description: "",
            status: blocked ? "blocked" : "in_review",
            priority: "medium", ordinal: 0,
            prURL: blocked ? nil : "https://github.com/spinyfin/mono/pull/5401",
            deletedAt: nil,
            createdAt: "2026-12-21T12:00:00Z", updatedAt: "2026-12-21T12:00:00Z"
        )
        task.shortID = 88
        task.originTaskShortId = 42
        task.originPrNumber = 5313
        task.createdVia = "pr_review:scope-followup:fixture"
        if blocked {
            task.blockedReason = "awaiting_operator_answer"
            task.blockedDetail = "Keep this finding in a follow-up, or fix it in the origin PR?"
            task.operatorQuestion = OperatorQuestion.parse([
                "id": "oq_followup_origin",
                "asked_at": "1797887623",
                "execution_id": "followup-worker",
                "text": "Keep this finding in a follow-up, or fix it in the origin PR?",
                "answer_type": ["kind": "yes_no"],
                "explanation": "Context:\nThe review of PR 5313 filed one finding.\nYes:\nKeeps a follow-up item for the finding.\nNo:\nThe revision resumes and fixes it in that PR.\nRecommendation:\nYes, the finding is out of scope for the origin PR.",
            ] as [String: Any])
            task.reviewSection = .needsAttention
            task.reviewSectionReported = true
        }
        return task
    }

    private static func makeFollowupPopoverView(blocked: Bool) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.products = [
            WorkProduct(
                id: "fixture",
                name: "Boss",
                slug: "boss",
                description: "",
                repoRemoteURL: "git@github.com:spinyfin/mono.git",
                status: "active",
                createdAt: "2026-12-21T12:00:00Z",
                updatedAt: "2026-12-21T12:00:00Z"
            )
        ]
        let task = makeFollowupTask(blocked: blocked)
        return WorkCardPopoverView(model: model, task: task)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func makeFollowupView(state: String?) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let task = makeFollowupTask(blocked: state == "followup-blocked-question")
        let column: WorkBoardColumnKey = .review
        let snapshot = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: column,
                projectName: "Boss",
                productRepoURL: "git@github.com:spinyfin/mono.git"
            )
        )
        return WorkBoardCardItem(
            task: task, column: column, snapshot: snapshot, model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .padding(20)
    }

    private static func makeStandardView(state: String?) -> some View {
        let isDone = state == "done"
        let isDocOnly = state == "doc-only-no-link" || state == "doc-only-doc-link"
        let model = ComponentCaptureContext.makeDisconnectedModel()
        var task = WorkTask(
            id: "card-fixture", productID: "fixture", projectID: isDocOnly ? "project-fixture" : nil,
            kind: isDocOnly ? "project_task" : "chore",
            name: isDocOnly ? "Human attention: getting the operator's attention well" : "Improve keyboard routing",
            description: "",
            status: isDone ? "done" : "in_review", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 42
        task.mergeBlockingState = blockingState(for: state)
        if task.mergeBlockingState != nil {
            task.ciRequiredState = "fail"
        }
        task.provenance = WorkProvenance.parse([
            "creator_kind": "review", "creator_label": "Review", "created_at": task.createdAt,
            "summary": "Created from PR #4870 post-merge PR review (2 findings)",
        ])
        var context = WorkCardSnapshotContext(column: isDone ? .done : .review, projectName: "Boss")
        if isDocOnly {
            // A PR that changes only documentation: no review guide, and (when
            // the engine attaches the changed doc) the shared doc affordance.
            task.reviewGuideEligible = false
            task.reviewGuideSkipReason = "No guide: doc-only PR"
        }
        if state == "doc-only-doc-link" {
            context.designDocPresentation = ProjectDesignDocAffordancePresentation(
                systemImage: "doc.text", tooltip: "Design doc",
                accessibilityLabel: "Open design doc", kind: .resolved
            )
        }
        let column: WorkBoardColumnKey = isDone ? .done : .review
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        return WorkBoardCardItem(
            task: task, column: column, snapshot: snapshot, model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .padding(20)
    }
}
