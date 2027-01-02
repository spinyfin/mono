import SwiftUI

/// Live worker details, including every recorded experiment arm and launch outcome.
struct WorkerDetailsView: View {
    let worker: WorkerSlotLiveSlice

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Worker details").font(.headline)
            Text(worker.name ?? "Worker").font(.subheadline)
            let identity = worker.workerIdentity
            if !identity.isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    if let driver = identity.driverDisplayName {
                        Text("Driver: \(driver)")
                            .font(.caption)
                            .accessibilityLabel("Driver \(driver)")
                    }
                    if let modelID = identity.exactModelID {
                        Text("Model: \(modelID)")
                            .font(.caption)
                            .textSelection(.enabled)
                            .accessibilityLabel("Model \(modelID)")
                    }
                }
                .foregroundStyle(.secondary)
            }
            ScrollView {
                Text(worker.experiments.tooltip)
                    .font(.caption)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: 320)
        }
        .padding(16)
        .frame(width: 380)
    }
}
