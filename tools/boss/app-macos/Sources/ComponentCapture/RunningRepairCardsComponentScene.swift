import SwiftUI

/// A merge-requested card beside its conflict-fix revision, as the engine
/// places them: the original stays in Done's Merging section, and the revision
/// has a Doing card only while a worker is running it.
@MainActor
enum RunningRepairCardsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "running-repair-cards",
        summary: "Merging card, its repair revision and its merge popover",
        defaultSize: CGSize(width: 1200, height: 440),
        states: ["running", "queued"],
        makeView: { context in AnyView(makeView(running: context.state != "queued")) }
    )

    private static func makeView(running: Bool) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let pr = "https://github.com/spinyfin/mono/pull/4879"
        var original = WorkTask(
            id: "original", productID: "fixture", projectID: nil, kind: "chore",
            name: "Improve keyboard routing", description: "", status: "in_review",
            priority: "medium", ordinal: 0, prURL: pr, deletedAt: nil,
            createdAt: "2026-12-24T12:00:00Z", updatedAt: "2026-12-24T12:00:00Z"
        )
        original.shortID = 42
        original.ciRequiredState = "success"
        original.reviewRequiredState = "approved"
        original.prMergeableState = "conflicting"
        original.mergeQueueState = "merge_requested"
        original.mergeIntent = WorkMergeIntent(status: "active")
        original.hasInProgressRevision = true
        original.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: resolving conflicts",
            detail: "Boss is fixing the merge conflict (Resolve merge conflict is \(running ? "running" : "queued")).",
            tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you.",
            runningRevisionID: running ? "repair" : nil
        )
        var repair = WorkTask(
            id: "repair", productID: "fixture", projectID: nil, kind: "revision",
            name: "Resolve merge conflict", description: "", status: running ? "active" : "todo",
            priority: "medium", ordinal: 1, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-24T12:00:00Z", updatedAt: "2026-12-24T12:00:00Z"
        )
        repair.shortID = 43
        repair.parentTaskId = original.id
        repair.revisionSeq = 1
        repair.revisionParentPrUrl = pr
        repair.boardFoldedRevision = !running
        model.choresByProductID = ["fixture": [original]]
        model.productLevelRevisionsByProductID = ["fixture": [repair]]
        model.selectedWorkProductID = "fixture"
        model.includeChores = true

        // Both columns hold exactly what the board's own placement leaves in them.
        func column(_ title: String, _ section: String, _ key: WorkBoardColumnKey, _ items: [WorkTask]) -> some View {
            VStack(alignment: .leading, spacing: 8) {
                Text(title).font(.title3).bold()
                Text(section).font(.caption).foregroundStyle(.secondary)
                if items.isEmpty {
                    Text("No cards").font(.caption).foregroundStyle(.secondary)
                } else {
                    WorkBoardSectionItemsView(items: items, column: key, boardStyle: .productDefault, model: model)
                }
            }
            .frame(width: 380, alignment: .topLeading)
        }
        let merge = WorkCardSnapshot.build(
            task: original, context: WorkCardSnapshotContext(column: .done, projectName: "Boss")
        ).statuses.first { $0.id == .merge && !$0.summary.isEmpty }
        return HStack(alignment: .top, spacing: 24) {
            column("Doing", "Coding", .doing, model.workItems(in: .doing))
            column("Done", "Merging", .done, model.workItems(in: .done).filter(\.isInMergingSection))
            VStack(alignment: .leading, spacing: 6) {
                Text("Original's merge popover").font(.caption.bold())
                if let merge {
                    WorkCardStatusPopoverContent(
                        status: merge,
                        mergeActions: WorkMergeActionHandlers(openRunningRevision: {})
                    )
                    .background(.background)
                    .border(.separator)
                }
            }
            .frame(width: 320, alignment: .leading)
        }
        .padding(24)
        .frame(maxHeight: .infinity, alignment: .top)
    }
}
