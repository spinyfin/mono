import SwiftUI

/// Under the driver shares: whether automatic routing uses OpenRouter's share.
/// The share's scope is on the OpenRouter row's tooltip; only the switch-off
/// state needs a standing notice.
struct OpenRouterShareNote: View {
    var body: some View {
        WindowScopedOrLegacyModel {
            OpenRouterShareNoteBody()
        }
    }
}

private struct OpenRouterShareNoteBody: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    var body: some View {
        if !chatModel.isOpenRouterTrafficAllocationEnabled {
            OpenRouterNotice(
                "OpenRouter traffic allocation is switched off (openrouter_traffic_allocation). Automatic routing skips OpenRouter and keeps the saved share; pins still run.")
                .font(.caption)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// Settings > Engine > driver traffic: OpenRouter's maximum workers and weekly
/// dollar limit. The engine owns the figures and the rules; these views show
/// them and send changes.
struct OpenRouterControls: View {
    var body: some View {
        WindowScopedOrLegacyModel {
            OpenRouterControlsBody()
        }
    }
}

private struct OpenRouterControlsBody: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if chatModel.openRouterKeyStored == false {
                OpenRouterNotice(
                    "No OpenRouter API key is set. Add one in the OpenRouter section above; OpenRouter work waits until a key is saved.")
                    .font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let setting = chatModel.driverEffectiveRouting.openrouterMaxWorkers {
                OpenRouterWorkersControl(setting: setting)
            }
            OpenRouterWeeklyBudgetControl()
        }
        .padding(.vertical, 2)
    }
}

/// An orange line for a state in which OpenRouter settings are not in effect.
private struct OpenRouterNotice: View {
    let text: String

    init(_ text: String) {
        self.text = text
    }

    var body: some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }
}

private struct OpenRouterWorkersControl: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }
    let setting: OpenRouterMaxWorkersSetting

    var body: some View {
        Stepper(
            value: Binding(get: { setting.maxWorkers }, set: { chatModel.setOpenRouterMaxWorkers($0) }),
            in: setting.range
        ) {
            DriverMaxWorkersStepperLabel(
                tint: DriverSlug.openrouter.tint,
                title: "OpenRouter maximum workers",
                value: setting.maxWorkers
            )
        }
        .accessibilityLabel("OpenRouter maximum workers")
        .accessibilityValue("\(setting.maxWorkers)")
        .help("Unpinned work over the maximum moves to another eligible provider; pinned work waits.")
    }
}

private struct OpenRouterWeeklyBudgetControl: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    private var budget: OpenRouterWeeklyBudgetStatus? {
        chatModel.driverEffectiveRouting.openrouterBudget
    }

    var body: some View {
        DriverDollarLimitControl(
            tint: DriverSlug.openrouter.tint,
            title: "OpenRouter weekly limit",
            fieldLabel: "Weekly limit (USD)",
            placeholder: "10",
            accessibilityLabel: "OpenRouter weekly limit in USD",
            limitUsd: budget?.limitUsd,
            help: "Whole dollars. Resets Monday at midnight in the host's local time zone. 0 stops new OpenRouter launches; work already running can overshoot the limit.",
            onSave: { chatModel.setOpenRouterWeeklyBudget(limitUsd: $0) }
        ) {
            if !chatModel.isOpenRouterWeeklyBudgetEnabled {
                OpenRouterNotice(
                    "The weekly limit is switched off (openrouter_weekly_budget). The limit is not enforced until it is switched on again.")
                    .font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}
