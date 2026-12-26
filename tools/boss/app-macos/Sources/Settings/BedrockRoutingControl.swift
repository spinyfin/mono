import SwiftUI

/// Settings > Engine > driver traffic: whether Bedrock takes a share of the
/// split or only overflow. Only the engine changes the value; an engine that
/// does not report it gets no control.
struct BedrockRoutingControl: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        if let routing = chatModel.driverEffectiveRouting.bedrockRouting {
            VStack(alignment: .leading, spacing: 4) {
                Picker(
                    "Bedrock routing",
                    selection: Binding(get: { routing.mode }, set: { chatModel.setBedrockRoutingMode($0) })
                ) {
                    ForEach(BedrockRoutingSetting.Mode.allCases, id: \.self) { mode in
                        Text(mode.title).tag(mode)
                    }
                }
                .pickerStyle(.segmented)
                // With the kill switch off the mode changes nothing.
                .disabled(!routing.overflowEnabled)
                Text(routing.note)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}
