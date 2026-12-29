import SwiftUI

/// Real board cards spanning active, idle, failed, and empty presentation.
@MainActor
enum CompositorStatusComponentScene {
    static let scene = ComponentCaptureScene(
        name: "compositor-status",
        summary: "Working and idle cards with elevated shadows",
        defaultSize: CGSize(width: 740, height: 300),
        states: ["single", "multiple", "empty", "failure", "reduce-motion",
                 "selected", "highlighted", "blocked", "deferred"],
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
            } else if ["selected", "highlighted", "blocked", "deferred"].contains(state) {
                card(model: model, chrome: state)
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

    private static func card(model: ChatViewModel, working: Bool = true, failed: Bool = false,
                             chrome: String? = nil) -> some View {
        var task = WorkTask(
            id: chrome ?? (working ? "working" : "idle"), productID: "fixture", projectID: nil, kind: "task",
            name: chromeTitle(chrome, working: working), description: "",
            status: failed || chrome == "blocked" ? "blocked" : working && chrome == nil ? "active" : "todo",
            priority: "medium", ordinal: 0,
            prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100"
        )
        if failed {
            task.dispatchFailedReason = "spawn_failed"
            task.dispatchFailedError = "The worker could not start."
        }
        if chrome == "deferred" { task.deferred = true }
        let worker = WorkerLiveState(
            name: "Spock", slotId: 1, runId: "fixture-run", model: "gpt-6", shellPid: 0,
            lastEventAt: nil, currentTool: "Read", lastToolEndedAt: nil, activity: .working,
            liveStatus: "Inspecting project files", liveStatusAt: nil, recoveryStatus: nil,
            tmuxHosted: true, workItemId: task.id
        )
        let showingLive = working && !failed && chrome == nil
        let column: WorkBoardColumnKey = showingLive ? .doing : .backlog
        var context = WorkCardSnapshotContext(
            column: column, projectName: "Boss", liveState: showingLive ? worker : nil,
            liveStatus: showingLive ? "Inspecting project files" : nil, boardStyle: .elevated
        )
        context.isSelected = chrome == "selected"
        context.isFrontierHighlighted = chrome == "highlighted"
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        return WorkBoardCardItem(
            task: task, column: column, snapshot: snapshot, model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .frame(width: 330)
    }

    private static func chromeTitle(_ chrome: String?, working: Bool) -> String {
        switch chrome {
        case "selected": return "Selected keyboard routing"
        case "highlighted": return "Frontier keyboard routing"
        case "blocked": return "Blocked keyboard routing"
        case "deferred": return "Deferred keyboard routing"
        default: return working ? "Verify keyboard routing" : "Update keyboard documentation"
        }
    }
}
