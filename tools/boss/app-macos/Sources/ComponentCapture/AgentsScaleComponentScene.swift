import SwiftUI

/// The whole Agents view with few and with many main-pool workers. Terminal
/// surfaces are stand-ins: nothing is spawned or attached.
@MainActor
enum AgentsScaleComponentScene {
    static let scene = ComponentCaptureScene(
        name: "agents-scale",
        summary: "Agents view with 3, 32 and 100 workers",
        defaultSize: CGSize(width: 1400, height: 900),
        states: ["3", "32", "100", "100-past-roster"]
    ) { context in
        let state = context.state ?? "3"
        let count = Int(state.prefix { $0.isNumber }) ?? 3
        // Names past the crew roster are the newest workers, so the usual
        // oldest-first order puts them on the last pages.
        let newestFirst = state == "100-past-roster"
        let roster = TrekPortraitGrid.workerNames
        let slots = WorkersWorkspaceModel.mainSlotRanges.flatMap { Array($0) }
        let workspace = WorkersWorkspaceModel(diagnostics: SpawnDiagnosticsLog(directory: nil))
        let workers = slots.prefix(count).enumerated().map { index, slot in
            let order = newestFirst ? count - index : index
            return WorkerLiveState(
                name: index < roster.count ? roster[index] : "Ensign \(index - roster.count + 1)",
                slotId: slot, runId: "run-\(index)", model: "opus", shellPid: 1,
                lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
                activity: .working, liveStatus: "Working through the change", liveStatusAt: nil,
                recoveryStatus: nil, tmuxHosted: true, agentType: "coding",
                hostId: WorkerLiveState.localHostId,
                startedAt: String(format: "2027-01-01T00:%02d:%02dZ", order / 60, order % 60),
                pool: "main", workItemName: "Sample task \(index + 1)"
            )
        }
        for worker in workers {
            _ = workspace.attachWorkerPane(EngineAttachRequest(
                runId: worker.runId, slotId: worker.slotId, sessionName: "capture-\(worker.slotId)",
                tmuxSocketPath: "/nonexistent/capture.sock", summary: nil, taskTitle: worker.workItemName
            ))
        }
        let liveStates = LiveWorkerStateStore()
        liveStates.update(states: workers)
        var view = WorkersDetailView(
            workspace: workspace, liveStates: liveStates,
            remotePanes: RemotePaneViewerModel(), isVisible: true
        )
        view.terminalContent = { _, session, _, _ in
            AnyView(Text("$ \(session.displayTitle) terminal")
                .font(.system(size: 10, design: .monospaced))
                .foregroundStyle(.white.opacity(0.7))
                .padding(8)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(Color.black))
        }
        return AnyView(view.frame(width: context.size.width, height: context.size.height))
    }
}
