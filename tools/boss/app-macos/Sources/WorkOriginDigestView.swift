import SwiftUI

/// Addresses the event itself, even when it has aged out of the recent digest.
struct WorkOriginDigestView: View {
    @ObservedObject var model: ChatViewModel
    let eventID: String
    @Environment(\.dismiss) private var dismiss
    @State private var expanded = true

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("Origin · Digest entry").font(.headline)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let detail = model.gatekeeperEventDetailsByID[eventID] {
                ScrollView {
                    GatekeeperDigestEventCard(
                        detail: detail,
                        workItemLabel: model.gatekeeperSubjectLabel(for: detail.event),
                        productName: nil,
                        isExpanded: expanded,
                        isLoadingDetail: model.gatekeeperEventLoadingIDs.contains(eventID),
                        detailError: model.gatekeeperEventErrorsByID[eventID],
                        now: Date(),
                        targetLabel: { model.gatekeeperWorkItemLabel(workItemID: $0) },
                        onToggleExpand: { expanded.toggle() },
                        onRevealWorkItem: { model.engine.sendRevealWorkItem(id: $0); dismiss() }
                    )
                }
            } else if let error = model.gatekeeperEventErrorsByID[eventID] {
                Label("This digest entry could not be loaded.", systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.secondary).help(error)
            } else if model.isConnected {
                ProgressView("Loading digest entry…")
            } else {
                Label("Reconnect to load this digest entry.", systemImage: "wifi.slash")
                    .foregroundStyle(.secondary)
            }
            Button("Refresh") { model.loadGatekeeperEventDetail(eventId: eventID) }
                .disabled(!model.isConnected || model.gatekeeperEventLoadingIDs.contains(eventID))
        }
        .padding(20)
        .frame(width: 680, height: 480, alignment: .topLeading)
        .task(id: eventID) { model.loadGatekeeperEventDetail(eventId: eventID) }
        .onChange(of: model.isConnected) { _, connected in
            if connected { model.loadGatekeeperEventDetail(eventId: eventID) }
        }
    }
}
