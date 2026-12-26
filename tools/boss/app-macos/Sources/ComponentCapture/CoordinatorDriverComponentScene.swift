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
                title: "Driver",
                setting: EngineStringSetting(
                    key: "coordinator.driver", description: "Driver",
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

@MainActor
enum CoordinatorStatusSummaryComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-status-summary",
        summary: "Interactive coordinator desired vs. running status summary",
        defaultSize: CGSize(width: 620, height: 180),
        states: ["claude", "codex-native-chat-off"],
        makeView: { context in
            let status: CoordinatorConfigStatus
            if context.state == "codex-native-chat-off" {
                status = CoordinatorConfigStatus(
                    driver: "claude",
                    configuredDriver: "codex",
                    model: "sonnet",
                    effort: "default",
                    configuredModel: "sonnet",
                    envOverrideVar: nil,
                    envOverrideValue: nil,
                    running: true,
                    runningDriver: "claude",
                    runningModel: "sonnet",
                    runningEffort: "default",
                    restartPending: false,
                    busy: false,
                    enabled: true,
                    nativeChatEnabled: false
                )
            } else {
                status = CoordinatorConfigStatus(
                    driver: "claude",
                    configuredDriver: "claude",
                    model: "sonnet",
                    effort: "default",
                    configuredModel: "sonnet",
                    envOverrideVar: nil,
                    envOverrideValue: nil,
                    running: true,
                    runningDriver: "claude",
                    runningModel: "sonnet",
                    runningEffort: "default",
                    restartPending: false,
                    busy: false,
                    enabled: true,
                    nativeChatEnabled: true
                )
            }
            return AnyView(
                CoordinatorStatusSummaryView(status: status, lane: .interactive)
                    .padding(20)
            )
        }
    )
}
