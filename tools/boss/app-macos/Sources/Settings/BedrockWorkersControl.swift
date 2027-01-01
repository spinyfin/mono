import SwiftUI

/// What Settings says about Bedrock's maximum workers and the live limit the
/// engine enforces under it. Only the engine changes either number.
struct BedrockWorkersState: Equatable, Sendable {
    var setting: BedrockMaxWorkersSetting
    /// Absent while the `bedrock_concurrency_cap` kill switch is off.
    var concurrency: BedrockConcurrencyLimit?

    /// With either kill switch off the maximum changes nothing, so it cannot
    /// be edited.
    var isEditable: Bool { setting.capEnabled && concurrency?.adaptiveEnabled != false }

    var notes: [String] {
        guard setting.capEnabled else {
            return ["The Bedrock concurrency cap is off, so no limit on Bedrock workers is enforced."]
        }
        guard let concurrency else { return [] }
        var notes: [String] = []
        if !concurrency.adaptiveEnabled {
            notes.append("Adaptive concurrency is off, so the limit is fixed at \(concurrency.limit) whatever the maximum is.")
        } else {
            if concurrency.limit < setting.maxWorkers {
                notes.append("The current limit is \(concurrency.limit), below the maximum of \(setting.maxWorkers).")
            }
            if let progress = concurrency.progressLine { notes.append(progress) }
            notes.append(concurrency.ruleNote)
        }
        if concurrency.occupancy > concurrency.limit {
            notes.append("Running workers are not stopped; new ones wait until the active count is below the limit.")
        }
        return notes
    }
}

/// Settings > Engine > driver traffic: the Bedrock concurrency block under the
/// shares. An engine that does not report a maximum gets the read-only note.
struct BedrockConcurrencyControls: View {
    var body: some View {
        WindowScopedOrLegacyModel {
            BedrockConcurrencyControlsBody()
        }
    }
}

private struct BedrockConcurrencyControlsBody: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    var body: some View {
        let routing = chatModel.driverEffectiveRouting
        if let setting = routing.bedrockMaxWorkers {
            BedrockWorkersControl(
                state: BedrockWorkersState(setting: setting, concurrency: routing.bedrockConcurrency),
                onChange: { chatModel.setBedrockMaxWorkers($0) }
            )
        } else if let concurrency = routing.bedrockConcurrency {
            BedrockConcurrencyNote(concurrency: concurrency)
        }
    }
}

private struct BedrockWorkersControl: View {
    let state: BedrockWorkersState
    let onChange: @MainActor (Int) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Stepper(
                value: Binding(get: { state.setting.maxWorkers }, set: { onChange($0) }),
                in: state.setting.range
            ) {
                DriverMaxWorkersStepperLabel(
                    tint: DriverSlug.bedrock.tint,
                    title: "Bedrock maximum workers",
                    value: state.setting.maxWorkers
                )
            }
            .disabled(!state.isEditable)
            // The system's disabled stepper is barely distinguishable.
            .opacity(state.isEditable ? 1 : 0.4)
            .accessibilityLabel("Bedrock maximum workers")
            .accessibilityValue("\(state.setting.maxWorkers)")

            VStack(alignment: .leading, spacing: 4) {
                if let concurrency = state.concurrency {
                    Text("Bedrock concurrency: \(concurrency.summary)")
                    if let line = concurrency.lastSignalLine(now: Date()) {
                        Text(line)
                            .help(FriendlyDate.absolute(epochSeconds: concurrency.lastSignalEpochS) ?? "")
                    }
                }
                ForEach(state.notes, id: \.self) { note in
                    Text(note)
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityElement(children: .combine)
        }
    }
}
