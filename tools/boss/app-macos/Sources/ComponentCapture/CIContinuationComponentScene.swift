import SwiftUI

/// A card whose worker finished ahead of its PR's CI, beside its CI and worker
/// popovers.
@MainActor
enum CIContinuationComponentScene {
    static let scene = ComponentCaptureScene(
        name: "ci-continuation",
        summary: "Doing card whose worker finished while CI is running or has failed",
        defaultSize: CGSize(width: 1060, height: 300),
        states: ["waiting", "failed", "failed_needs_attention", "failed_needs_attention_repairing"],
        makeView: { context in AnyView(makeView(state: context.state ?? "waiting")) }
    )

    private static func makeView(state: String) -> some View {
        var task = WorkTask(
            id: "ci-continuation-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Improve keyboard routing", description: "",
            status: "active", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 42
        task.hasInProgressCiFixRevision = state.hasSuffix("_repairing")
        task.ciContinuation = state.hasSuffix("_repairing") ? "failed_needs_attention" : state
        task.ciRequiredState = state.hasPrefix("failed") ? "fail" : "in_progress"
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let runtime = WorkTaskRuntime(
            workItemID: task.id, executionStatus: "completed", runStatus: "completed",
            executionID: "fixture-run", dispatchRetryAt: nil, dispatchWaitReason: nil,
            dispatchWaitSince: nil, dispatchWaitLabel: nil
        )
        let snapshot = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .doing, projectName: "Boss", runtime: runtime,
                liveStatus: WorkCardLiveStatus.resolve(task: task, column: .doing, runtime: runtime, liveState: nil)
            )
        )
        return HStack(alignment: .top, spacing: 16) {
            WorkBoardCardItem(
                task: task, column: .doing, snapshot: snapshot, model: model,
                revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
            )
            .frame(width: 320)
            popover("CI popover", snapshot.statuses.first { $0.id == .ci })
            popover("Worker popover", snapshot.statuses.first { $0.id == .worker })
        }
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    private static func popover(_ title: String, _ status: WorkCardStatus?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.caption.bold())
            if let status {
                WorkCardStatusPopoverContent(status: status)
                    .background(.background)
                    .border(.separator)
            } else {
                Text("No status to open").font(.caption).foregroundStyle(.secondary)
            }
        }
        .frame(width: 320, alignment: .leading)
    }
}
