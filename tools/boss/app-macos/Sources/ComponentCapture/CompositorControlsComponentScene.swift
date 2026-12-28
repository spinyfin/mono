import SwiftUI

/// Rollback renders the original controls with all three runtime switches off.
@MainActor
enum CompositorControlsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "compositor-controls",
        summary: "Floating shadows, update status, comment activity, and progress labels",
        defaultSize: CGSize(width: 660, height: 380),
        states: ["legacy", "current"],
        makeView: { context in
            var policy = CompositorPolicy()
            if context.state == "legacy" {
                policy.explicitShadowPaths = false
                policy.staticProgress = false
                policy.suspendHiddenAnimations = false
            }
            return AnyView(controls.compositorPolicy(policy))
        }
    )

    static var controls: some View {
        VStack(alignment: .leading, spacing: 24) {
            HStack(spacing: 24) {
                UpdateStatusToast(feedback: .checking)
                UpdateStatusToast(feedback: .networkError("Unable to reach the update server"))
            }
            UpdateStatusToast(feedback: .upToDate)
            CoordinatorChatJumpToLatestButton(labelPadding: CGSize(width: 8, height: 4), action: {})
            ThinkingIndicatorView()
            ProgressView("Loading…")
            ProgressView(value: 0.5) { Text("Downloading") }
        }
        .padding(24)
    }
}
