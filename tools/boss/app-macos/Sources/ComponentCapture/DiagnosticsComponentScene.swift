import SwiftUI

/// The Diagnostics window's Events and Logs tabs, rendered without launching `Boss.app`.
@MainActor
enum DiagnosticsComponentScene {
    static let defaultSize = CGSize(width: 960, height: 520)

    static let scene = ComponentCaptureScene(
        name: "diagnostics",
        summary: "Diagnostics window: Events and Logs tabs",
        defaultSize: defaultSize,
        states: ["events", "logs"],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "events", size: context.size))
        }
    )

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let content: AnyView
        switch state {
        case "logs":
            content = AnyView(LogViewer())
        default:
            content = AnyView(ActivityLogView().environmentObject(model))
        }
        return content
            .frame(width: size.width, height: size.height)
            .background(Color(nsColor: .windowBackgroundColor))
    }
}
