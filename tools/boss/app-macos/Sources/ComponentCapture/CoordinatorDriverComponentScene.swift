import SwiftUI

@MainActor
enum CoordinatorDriverComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-driver",
        summary: "Interactive coordinator driver settings",
        defaultSize: CGSize(width: 620, height: 180),
        states: ["claude", "codex", "native-chat-off", "error"],
        makeView: { context in
            AnyView(CoordinatorDriverPickerRow(
                title: "Interactive driver",
                setting: EngineStringSetting(
                    key: "coordinator.driver", description: "Interactive driver",
                    defaultValue: "claude", value: context.state == "claude" ? "claude" : "codex",
                    allowedValues: ["claude", "codex"], allowsCustom: false
                ),
                nativeChatEnabled: context.state != "native-chat-off",
                isSaving: false,
                errorMessage: context.state == "error" ? "Could not save coordinator settings." : nil,
                onSelect: { _ in }
            ).padding(20))
        }
    )
}
