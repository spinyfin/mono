import SwiftUI

/// Under the driver shares: what OpenRouter's share covers, and whether
/// automatic routing uses it at all.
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
        VStack(alignment: .leading, spacing: 4) {
            Text("The OpenRouter share applies to small coding tasks and small revisions of implementation tasks only (excluding CI fixes and conflict repairs).")
                .foregroundStyle(.secondary)
            if !chatModel.isOpenRouterTrafficAllocationEnabled {
                OpenRouterNotice(
                    "OpenRouter traffic allocation is switched off (openrouter_traffic_allocation). Automatic routing skips OpenRouter and keeps the saved share; pins still run.")
            }
        }
        .font(.caption)
        .fixedSize(horizontal: false, vertical: true)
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
        VStack(alignment: .leading, spacing: 4) {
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
            Text("Unpinned work over the maximum moves to another eligible provider; pinned work waits.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

private struct OpenRouterWeeklyBudgetControl: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    private var budget: OpenRouterWeeklyBudgetStatus? {
        chatModel.driverEffectiveRouting.openrouterBudget
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Circle()
                    .fill(DriverSlug.openrouter.tint)
                    .frame(width: 8, height: 8)
                Text("OpenRouter weekly limit")
                    .font(.body.weight(.medium))
            }
            if let budget {
                status(budget)
            } else {
                Text("OpenRouter spend is unavailable from this engine.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if !chatModel.isOpenRouterWeeklyBudgetEnabled {
                OpenRouterNotice(
                    "The weekly limit is switched off (openrouter_weekly_budget). The limit is not enforced until it is switched on again.")
                    .font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
            }
            WholeDollarLimitField(
                label: "Weekly limit (USD)",
                placeholder: "10",
                accessibilityLabel: "OpenRouter weekly limit in USD",
                limitUsd: budget?.limitUsd,
                onSave: { chatModel.setOpenRouterWeeklyBudget(limitUsd: $0) }
            )
            Text("Whole dollars. Zero stops all new OpenRouter launches; there is no unlimited value. Runs already in progress finish, so spend can overshoot by the work in flight. The week starts Monday at midnight in the host's local time zone.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func status(_ budget: OpenRouterWeeklyBudgetStatus) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(budget.spendLine)
                .monospacedDigit()
                .foregroundStyle(statusColor(budget.state))
            Group {
                Text("OpenRouter's reported usage, excluding its card fee.")
                ForEach(budget.estimateLines, id: \.self) { line in
                    Text(line)
                }
                if let reset = FriendlyDate.format(epochSeconds: budget.resetsAtEpochS, includeTodayLabel: true) {
                    Text("Resets \(reset)")
                        .help(FriendlyDate.absolute(epochSeconds: budget.resetsAtEpochS) ?? "")
                }
                if let reason = budget.reason {
                    EngineText(reason)
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private func statusColor(_ state: OpenRouterBudgetState) -> Color {
        switch state {
        case .ok: return .primary
        case .nearLimit: return .orange
        case .limitReached, .unavailable: return .red
        }
    }
}
