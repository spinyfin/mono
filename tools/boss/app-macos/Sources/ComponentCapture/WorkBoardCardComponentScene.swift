import SwiftUI

/// Real `WorkBoardCardItem` (the card with its board-level modifiers) for a
/// Review and a Done card carrying recorded provenance, and for Review cards
/// whose failing checks Boss is fixing with and without a queue rejection, and
/// for a project task whose PR is doc-only, without and with the doc link.
@MainActor
enum WorkBoardCardComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-board-card",
        summary: "Kanban work card as mounted on the board",
        defaultSize: CGSize(width: 360, height: 220),
        states: ["review", "done", "fixing-checks", "queue-rejected-checks", "doc-only-no-link", "doc-only-doc-link"],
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
