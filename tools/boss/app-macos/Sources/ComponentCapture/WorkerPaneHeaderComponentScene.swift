import SwiftUI

/// Real Agents worker-pane headers for OpenRouter and Bedrock workers, a long
/// model name, and the pre-confirmation state where only the driver is known.
@MainActor
enum WorkerPaneHeaderComponentScene {
    static let states = [
        "openrouter-ergo",
        "bedrock-ergo",
        "openrouter-long-model",
        "model-unknown",
    ]

    static let scene = ComponentCaptureScene(
        name: "worker-pane-header",
        summary: "Worker pane header with driver and model identity",
        defaultSize: CGSize(width: 460, height: 104),
        states: states,
        makeView: { context in
            let state = context.state ?? "openrouter-ergo"
            let fixture = Fixture(state: state)
            let runId = "capture-\(state)"
            let session = TerminalPaneSession(
                id: runId, role: .worker(slot: 1),
                launchSpec: TerminalLaunchSpec(fontSize: 10, workingDirectory: "/tmp", initialInput: "")
            )
            let live = WorkerLiveState(
                name: "Riker",
                slotId: 1,
                runId: runId,
                model: fixture.launchModel,
                observedModel: fixture.observedModel,
                shellPid: 0,
                lastEventAt: nil,
                currentTool: nil,
                lastToolEndedAt: nil,
                activity: .working,
                liveStatus: "Inspecting the worker pane header",
                liveStatusAt: nil,
                recoveryStatus: nil,
                tmuxHosted: true,
                agentType: "coding",
                projectName: "Token Usage window",
                workItemId: "task_header_identity",
                workItemName: "Show the driver and model in the worker pane header",
                workItemShortId: 7165,
                productId: "prod_boss",
                productName: "Boss",
                prURL: fixture.prURL,
                driver: fixture.driver
            )
            let snapshot = WorkerSlotSnapshot.build(
                slot: WorkerSlot(
                    slotId: 1, session: session, runId: runId,
                    summary: "reading the retry test", taskTitle: nil
                ),
                liveState: live
            )
            return AnyView(
                WorkerSlotView(
                    runtime: .shared,
                    snapshot: snapshot,
                    terminalContent: { _, _, _, _ in
                        AnyView(Color(nsColor: .textBackgroundColor))
                    }
                )
                .frame(width: context.size.width, height: context.size.height)
            )
        }
    )

    private struct Fixture {
        let driver: String
        let launchModel: String
        let observedModel: String?
        let prURL: String?

        init(state: String) {
            switch state {
            case "bedrock-ergo":
                driver = "bedrock"
                launchModel = "global.amazon.ergo-1.0"
                observedModel = "global.amazon.ergo-1.0"
                prURL = nil
            case "openrouter-long-model":
                driver = "openrouter"
                launchModel = "vendor.unmapped-long-model-id-abcdefghijklmnopqrstuvwxyz"
                observedModel = "vendor.unmapped-long-model-id-abcdefghijklmnopqrstuvwxyz"
                prURL = "https://github.com/spinyfin/mono/pull/5999"
            case "model-unknown":
                driver = "bedrock"
                launchModel = "amazon/ergo-1.0"
                observedModel = nil
                prURL = nil
            default:
                driver = "openrouter"
                launchModel = "amazon/ergo-1.0"
                observedModel = "amazon/ergo-1.0"
                prURL = nil
            }
        }
    }
}
