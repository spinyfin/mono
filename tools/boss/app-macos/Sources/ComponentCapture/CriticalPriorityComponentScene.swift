import SwiftUI

/// The real `CriticalPriorityBanner`, fed the engine's pending-request payload.
@MainActor
enum CriticalPriorityComponentScene {
    static let scene = ComponentCaptureScene(
        name: "critical-priority",
        summary: "Critical-priority confirmation for the owner's ask and for a coordinator suggestion",
        defaultSize: CGSize(width: 850, height: 230),
        states: ["owner-ask", "coordinator-suggestion"],
        makeView: { context in
            let suggestion = context.state == "coordinator-suggestion"
            let model = ComponentCaptureContext.makeDisconnectedModel()
            var raw: [String: Any] = [
                "id": "request",
                "expires_at": Date().addingTimeInterval(300).timeIntervalSince1970,
                "items": [["id": "task-1", "name": "Fix the failing build on main"]],
            ]
            if suggestion {
                raw["reason"] = "main has been failing since 09:00, so no pull request can merge."
            } else {
                raw["ask"] = "Please set the build fix to critical."
            }
            model.criticalPriorityRequests = [CriticalPriorityRequest(raw)].compactMap { $0 }
            return AnyView(
                CriticalPriorityBanner(model: model)
                    .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )
}
