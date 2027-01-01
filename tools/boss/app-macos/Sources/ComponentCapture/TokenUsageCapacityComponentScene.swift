import SwiftUI

/// Token Usage window on its Capacity tab, with fixture router state seeded
/// into a disconnected model so the harness never talks to an engine.
@MainActor
enum TokenUsageCapacityComponentScene {
    static let defaultSize = CGSize(width: 1240, height: 2000)

    static let scene = ComponentCaptureScene(
        name: "token-usage-capacity",
        summary: "Token Usage window, Capacity tab",
        defaultSize: defaultSize,
        states: ["populated", "caps", "antigravity", "empty", "error", "loading"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let captureScene: TokenUsageCaptureScene
            switch context.state {
            case "empty":
                captureScene = .capacityEmpty
                model.routerState.report = RouterStateFixtures.empty()
                model.routerState.receivedAt = Date()
            case "error":
                captureScene = .capacityError
                model.routerState.error = "The engine did not answer in time."
                model.routerState.receivedAt = Date()
            case "loading":
                captureScene = .capacity
                model.routerState.loading = true
            default:
                captureScene = .capacity
                var report = RouterStateFixtures.populated()
                if context.state == "caps" {
                    report.drivers = report.drivers.filter { ["kiro", "bedrock"].contains($0.driver) }
                } else if context.state == "antigravity" {
                    report.drivers = report.drivers.filter { ["agy", "agy-3p"].contains($0.driver) }
                }
                model.routerState.report = report
                model.routerState.receivedAt = Date()
            }
            return AnyView(
                TokenUsageWindow(chatModel: model, captureScene: captureScene)
                    .frame(width: context.size.width, height: context.size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )
}