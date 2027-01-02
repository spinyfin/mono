import SwiftUI

/// Token Usage window on its Routing tab, with fixture decisions seeded into a
/// disconnected model so the harness never talks to an engine.
@MainActor
enum TokenUsageRoutingComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 820)

    static let scene = ComponentCaptureScene(
        name: "token-usage-routing",
        summary: "Token Usage window, Routing tab",
        defaultSize: defaultSize,
        states: ["populated", "empty", "error", "expanded", "capped"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let captureScene: TokenUsageCaptureScene
            switch context.state {
            case "empty": captureScene = .routingEmpty
            case "error": captureScene = .routingError
            case "expanded": captureScene = .routingExpanded
            default: captureScene = .routing
            }
            switch captureScene {
            case .routingEmpty:
                model.routeDecisions.report = []
                model.routeDecisions.receivedAt = Date()
            case .routingError:
                model.routeDecisions.error = "The engine did not answer in time."
                model.routeDecisions.receivedAt = Date()
            default:
                model.routeDecisions.report = context.state == "capped"
                    ? (1...Int64(RouteFormatter.listLimit)).map {
                        RouteDecisionFixtures.weighted(id: $0, executionId: "execution-\($0)")
                    }
                    : RouteDecisionFixtures.populatedList()
                model.routeDecisions.receivedAt = Date()
            }
            return AnyView(
                TokenUsageWindow(chatModel: model, captureScene: captureScene)
                    .frame(width: context.size.width, height: context.size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )
}
