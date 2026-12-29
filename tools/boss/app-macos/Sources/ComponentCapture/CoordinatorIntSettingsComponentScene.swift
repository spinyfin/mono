import SwiftUI

/// Interactive Coordinator section of Engine Settings (`WorkerSettingsPane`),
/// showing runtime integer controls for thread inactivity and history retention.
@MainActor
enum CoordinatorIntSettingsComponentScene {
    static let defaultSize = CGSize(width: 700, height: 940)

    static let supportedStates = [
        "before",
        "default",
        "custom-retention",
        "validation-error",
        "saving",
        "confirm-shorten",
    ]

    static let scene = ComponentCaptureScene(
        name: "coordinator-int-settings",
        summary: "Coordinator thread inactivity and history retention settings in WorkerSettingsPane",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            AnyView(makeView(state: context.state ?? "default", size: context.size))
        }
    )

    static func makeView(state: String, size: CGSize) -> some View {
        if state == "confirm-shorten" {
            // System `confirmationDialog` chrome is not painted in a
            // never-presented capture window. This is the same title,
            // message, and confirm button the dialog uses.
            return AnyView(
                VStack(alignment: .leading, spacing: 16) {
                    Text(CoordinatorSettingsPresentation.historyRetentionConfirmTitle)
                        .font(.headline)
                    Text(CoordinatorSettingsPresentation.historyRetentionConfirmMessage(days: 9))
                        .font(.body)
                        .fixedSize(horizontal: false, vertical: true)
                    HStack(spacing: 12) {
                        Button(CoordinatorSettingsPresentation.historyRetentionConfirmButtonTitle, role: .destructive) {}
                        Button("Cancel", role: .cancel) {}
                    }
                    Divider()
                    Text("Presented when History Retention Apply or Return would shorten retention.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .padding(20)
                .frame(width: size.width, height: size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            )
        }

        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engineSettings = [
            EngineSetting(
                key: "default_pr_draft_mode",
                description: "Workers pass --draft to gh pr create unless overridden.",
                defaultEnabled: false,
                enabled: false
            ),
            EngineSetting(
                key: "workers.non_opus_permission_mode",
                description: "Permission mode for Sonnet/Haiku workers.",
                defaultEnabled: false,
                enabled: false
            ),
            EngineSetting(
                key: "coordinator.direct_developer_mode",
                description: "Coordinator files Boss bugs/features as chores.",
                defaultEnabled: false,
                enabled: false
            ),
            EngineSetting(
                key: "coordinator.auto_upgrade_when_idle",
                description: "Automatically upgrade the coordinator chat session while idle.",
                defaultEnabled: true,
                enabled: true
            ),
        ]
        model.engineStringSettings = [
            EngineStringSetting(
                key: CoordinatorSettingKey.interactiveDriver,
                description: "Driver for the interactive coordinator session.",
                defaultValue: "claude",
                value: "claude",
                allowedValues: ["claude", "codex"],
                allowsCustom: false
            ),
            EngineStringSetting(
                key: CoordinatorSettingKey.interactiveModel,
                description: "Claude model for the interactive coordinator session.",
                defaultValue: "opus",
                value: "opus",
                allowedValues: ["opus", "sonnet", "fable"],
                allowsCustom: true
            ),
            EngineStringSetting(
                key: CoordinatorSettingKey.interactiveEffort,
                description: "Reasoning effort level for the interactive coordinator session.",
                defaultValue: "default",
                value: "default",
                allowedValues: ["default", "low", "medium", "high", "xhigh", "max"],
                allowsCustom: false
            ),
        ]
        model.coordinatorsConfig = CoordinatorsConfigSnapshot(
            interactive: CoordinatorConfigStatus(
                model: "opus",
                effort: "default",
                configuredModel: "opus",
                envOverrideVar: nil,
                envOverrideValue: nil,
                running: true,
                runningModel: "opus",
                runningEffort: "default",
                restartPending: false,
                busy: false,
                enabled: true,
                nativeChatEnabled: true
            ),
            background: CoordinatorConfigStatus(
                model: "opus",
                effort: "medium",
                configuredModel: "opus",
                envOverrideVar: nil,
                envOverrideValue: nil,
                running: false,
                runningModel: nil,
                runningEffort: nil,
                restartPending: false,
                busy: false,
                enabled: false
            )
        )

        if state != "before" {
            let inactivityValue: Int64 = state == "custom-retention" ? 48 : 72
            let retentionValue: Int64 = state == "custom-retention" ? 90 : 0
            model.engineIntSettings = [
                EngineIntSetting(
                    key: CoordinatorSettingKey.threadInactivityHours,
                    description: "Hours without conversation or background agent activity before a coordinator thread expires.",
                    defaultValue: 72,
                    value: inactivityValue,
                    min: 1,
                    max: 720
                ),
                EngineIntSetting(
                    key: CoordinatorSettingKey.historyRetentionDays,
                    description: "Days of coordinator chat history kept. 0 keeps it forever.",
                    defaultValue: 0,
                    value: retentionValue,
                    min: 0,
                    max: 3650
                ),
            ]
        }

        if state == "validation-error" {
            model.intSettingErrors[CoordinatorSettingKey.threadInactivityHours] =
                "setting \"coordinator.thread_inactivity_hours\" must be between 1 and 720, got 999"
        } else if state == "saving" {
            model.pendingIntSettingKeys.insert(CoordinatorSettingKey.historyRetentionDays)
        }

        return AnyView(
            WorkerSettingsPane()
                .environmentObject(model)
                .frame(width: size.width, height: size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
        )
    }
}
