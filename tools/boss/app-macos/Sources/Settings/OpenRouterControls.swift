import SwiftUI

/// Under the driver shares: what OpenRouter's share covers, and whether
/// automatic routing uses it at all.
struct OpenRouterShareNote: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("The OpenRouter share applies to small coding tasks only.")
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
    @EnvironmentObject private var chatModel: ChatViewModel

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
    @EnvironmentObject private var chatModel: ChatViewModel
    let setting: OpenRouterMaxWorkersSetting

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Stepper(
                value: Binding(get: { setting.maxWorkers }, set: { chatModel.setOpenRouterMaxWorkers($0) }),
                in: setting.range
            ) {
                HStack(spacing: 8) {
                    Circle()
                        .fill(DriverSlug.openrouter.tint)
                        .frame(width: 8, height: 8)
                    Text("OpenRouter maximum workers")
                        .frame(minWidth: 168, alignment: .leading)
                    Text("\(setting.maxWorkers)")
                        .font(.body.monospacedDigit())
                }
            }
            .accessibilityLabel("OpenRouter maximum workers")
            .accessibilityValue("\(setting.maxWorkers)")
            Text("OpenRouter work over the maximum waits for a free slot.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

private struct OpenRouterWeeklyBudgetControl: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @State private var limitDraft = ""
    @State private var isEditing = false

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
            HStack(spacing: 8) {
                Text("Weekly limit (USD)")
                TextField("10", text: $limitDraft, onEditingChanged: { editing in
                    isEditing = editing
                })
                .labelsHidden()
                .accessibilityLabel("OpenRouter weekly limit in USD")
                .textFieldStyle(.roundedBorder)
                .frame(width: 96)
                .monospacedDigit()
                Button("Save") {
                    save()
                }
                .disabled(parsedDraft == nil)
            }
            Text("Whole dollars. Zero stops all new OpenRouter launches; there is no unlimited value. Runs already in progress finish, so spend can overshoot by the work in flight. The week starts Monday at midnight in the host's local time zone.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .onAppear { syncDraft(from: budget?.limitUsd) }
        .onChange(of: budget?.limitUsd) { _, newValue in
            if !isEditing {
                syncDraft(from: newValue)
            }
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

    private var parsedDraft: Int? {
        let trimmed = limitDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.allSatisfy(\.isASCII), trimmed.allSatisfy(\.isNumber),
              let value = Int(trimmed), value <= Int(UInt32.max) else {
            return nil
        }
        return value
    }

    private func syncDraft(from limitUsd: Int?) {
        limitDraft = limitUsd.map(String.init) ?? ""
    }

    private func save() {
        guard let value = parsedDraft else { return }
        isEditing = false
        chatModel.setOpenRouterWeeklyBudget(limitUsd: value)
    }

    private func statusColor(_ state: OpenRouterBudgetState) -> Color {
        switch state {
        case .ok: return .primary
        case .nearLimit: return .orange
        case .limitReached, .unavailable: return .red
        }
    }
}
