import BossClientKit
import BossClientProtocol
import SwiftUI

/// The paired engine and a way to forget this iPhone locally.
struct DeviceSessionSheet: View {
    @Bindable var model: AppModel
    @Environment(\.dismiss) private var dismiss
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var confirmUnpair = false

    var body: some View {
        NavigationStack {
            List {
                Section("Engine") {
                    row("Name", model.credentials?.engineName ?? "—")
                    row("Address", model.credentials?.endpoint.description ?? "—")
                    row("Engine version", engineVersion)
                    row("Health", Self.healthLabel(status: model.connectionStatus, engine: model.engineStatus))
                }
                Section("This iPhone") {
                    row("Device name", model.deviceName)
                    row("Device id", model.credentials?.deviceID ?? "—")
                    row("App version", model.identity.version)
                }
                Section {
                    Button("Unpair this iPhone", role: .destructive) {
                        confirmUnpair = true
                    }
                } footer: {
                    Text(
                        "Unpairing forgets the saved credentials on this iPhone. To revoke the device on the engine, run bossctl devices revoke on the Mac."
                    )
                }
            }
            .navigationTitle("Session")
#if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
#endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
            .confirmationDialog("Unpair this iPhone?", isPresented: $confirmUnpair, titleVisibility: .visible) {
                Button("Unpair", role: .destructive) {
                    model.unpair()
                    dismiss()
                }
            } message: {
                Text("The engine keeps this device until you revoke it with bossctl devices revoke.")
            }
            .onAppear {
                if captureFlags.presentUnpairConfirmation {
                    confirmUnpair = true
                }
            }
        }
    }

    private var engineVersion: String {
        let fromStatus = model.engineStatus?.engineVersion.trimmingCharacters(in: .whitespacesAndNewlines)
        if let fromStatus, !fromStatus.isEmpty { return fromStatus }
        return "—"
    }

    static func healthLabel(status: StreamStatus, engine: Boss_Client_V1_EngineStatus?) -> String {
        switch status {
        case .idle, .connecting: return "Connecting"
        case .unauthorized: return "Unpaired"
        case .upgradeRequired: return "Update required"
        case .failed: return "Disconnected"
        case .live: break
        }
        guard let engine else { return "Connected" }
        if engine.dispatchPaused { return "Dispatch paused" }
        switch engine.health {
        case .healthy: return "Healthy"
        case .degraded:
            return engine.healthMessage.isEmpty ? "Degraded" : "Degraded — \(engine.healthMessage)"
        case .unspecified, .UNRECOGNIZED(_):
            return engine.healthMessage.isEmpty ? "Unknown" : engine.healthMessage
        }
    }

    private func row(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(value)
                .font(.body)
                .textSelection(.enabled)
        }
        .padding(.vertical, 2)
    }
}
