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
            notes.append(
                "The maximum is not the current limit. The limit starts at 1 and steps up only after "
                    + "30 active minutes at the limit, with at least 100 admitted requests and under 5% throttled. "
                    + "A throttling storm or a final HTTP 429 steps it down."
            )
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
    @EnvironmentObject private var chatModel: ChatViewModel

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
                HStack(spacing: 8) {
                    Circle()
                        .fill(DriverSlug.bedrock.tint)
                        .frame(width: 8, height: 8)
                    Text("Bedrock maximum workers")
                        .frame(minWidth: 168, alignment: .leading)
                    Text("\(state.setting.maxWorkers)")
                        .font(.body.monospacedDigit())
                }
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
