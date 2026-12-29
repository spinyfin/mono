import SwiftUI

/// Real Agents chrome from wire-shaped engine activity snapshots.
@MainActor
enum WorkerActivityComponentScene {
    static let scene = ComponentCaptureScene(
        name: "worker-activity",
        summary: "Agents toolbar counts, pane badges and subtitles",
        defaultSize: CGSize(width: 1000, height: 800),
        states: ["background", "multiple", "question", "permission", "completed", "idle", "empty"],
        makeView: { context in
            guard let path = context.fixtureFile else { throw CocoaError(.fileReadNoSuchFile) }
            let data = try Data(contentsOf: URL(fileURLWithPath: path))
            let payloads = try JSONSerialization.jsonObject(with: data) as? [[String: Any]] ?? []
            let client = EngineClient(socketPath: "/tmp/unused-worker-activity-capture.sock")
            let workers = payloads.compactMap { client.parseWorkerLiveState($0) }
            let grid = AgentsGridModel()
            grid.apply(states: workers, viewers: [:], interactivePoolSize: 4, automationPoolSize: 8, reviewPoolSize: 16)
            return AnyView(VStack(spacing: 12) {
                AgentsToolbar(grid: grid, feedUnavailable: false)
                    .frame(height: 44)
                    .clipped()
                ForEach(workers, id: \.runId) { worker in
                    WorkerSlotView(
                        runtime: .shared,
                        snapshot: WorkerSlotSnapshot(
                            slotId: worker.slotId, runId: worker.runId,
                            summary: nil, taskTitle: worker.workItemName, session: nil,
                            live: WorkerSlotLiveSlice(worker), isPlaceholder: false,
                            cachedPersona: nil, viewerAttachFailure: nil
                        )
                    )
                    .frame(height: 200)
                    .clipped()
                }
                Spacer(minLength: 0)
            }
            .frame(width: context.size.width, height: context.size.height))
        }
    )
}
