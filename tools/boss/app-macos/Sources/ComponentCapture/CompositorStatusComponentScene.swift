import SwiftUI

/// Real board cards spanning active, idle, failed, and empty presentation.
@MainActor
enum CompositorStatusComponentScene {
    static let scene = ComponentCaptureScene(
        name: "compositor-status",
        summary: "Working and idle cards with elevated shadows",
        defaultSize: CGSize(width: 740, height: 300),
        states: ["single", "multiple", "empty", "failure", "reduce-motion"],
        makeView: { context in
            var policy = CompositorPolicy()
            if context.arguments.contains("--legacy-compositor") {
                policy.explicitShadowPaths = false
                policy.staticProgress = false
                policy.suspendHiddenAnimations = false
            }
            return AnyView(cards(state: context.state ?? "multiple")
                .compositorPolicy(policy)
                .environment(\.compositorReduceMotion, context.state == "reduce-motion"))
        }
    )

    static func cards(state: String) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        return HStack(alignment: .top, spacing: 24) {
            if state == "empty" {
                Text("No working tasks").foregroundStyle(.secondary)
            } else {
                card(model: model, working: true, failed: state == "failure")
                if state == "multiple" || state == "reduce-motion" {
                    card(model: model, working: false, failed: false)
                }
            }
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private static func card(model: ChatViewModel, working: Bool, failed: Bool) -> some View {
        var task = WorkTask(
            id: working ? "working" : "idle", productID: "fixture", projectID: nil, kind: "task",
            name: working ? "Verify keyboard routing" : "Update keyboard documentation", description: "",
            status: failed ? "blocked" : working ? "active" : "todo", priority: "medium", ordinal: 0,
            prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100"
        )
        if failed {
            task.dispatchFailedReason = "spawn_failed"
            task.dispatchFailedError = "The worker could not start."
        }
        let worker = WorkerLiveState(
            name: "Spock", slotId: 1, runId: "fixture-run", model: "gpt-6", shellPid: 0,
            lastEventAt: nil, currentTool: "Read", lastToolEndedAt: nil, activity: .working,
            liveStatus: "Inspecting project files", liveStatusAt: nil, recoveryStatus: nil,
            tmuxHosted: true, workItemId: task.id
        )
        let column: WorkBoardColumnKey = working ? .doing : .backlog
        let context = WorkCardSnapshotContext(
            column: column, projectName: "Boss", liveState: working && !failed ? worker : nil,
            liveStatus: working && !failed ? "Inspecting project files" : nil, boardStyle: .elevated
        )
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        return WorkBoardCardItem(
            task: task, column: column, snapshot: snapshot, model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .frame(width: 330)
    }
}
