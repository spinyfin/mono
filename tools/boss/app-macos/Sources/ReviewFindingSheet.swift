import SwiftUI

struct ReviewFindingSheet: View {
    @ObservedObject var store: ReviewFindingRoutingStore
    let workItemId: String
    let onRoute: (ReviewFindingAction) -> Void
    let onReload: () -> Void
    let onOpenItem: (String) -> Void
    let onClose: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("AI review findings").font(.title2.bold())
                Spacer()
                Button("Done", action: onClose).keyboardShortcut(.cancelAction)
            }
            if let session = store.sessions[workItemId] {
                Text("Choose findings to fix in this PR or follow up after merge. You can also merge without taking either action.")
                    .foregroundStyle(.secondary)
                if session.busy {
                    HStack {
                        ProgressView().controlSize(.small)
                        Text(session.isMutation ? "Routing findings…" : "Loading findings…")
                    }
                }
                if let error = session.error {
                    EngineText(error).foregroundStyle(.red).textSelection(.enabled)
                }
                if !session.busy {
                    Button("Reload findings", action: onReload)
                }
                if let snapshot = session.snapshot {
                    if let url = snapshot.prUrl.flatMap(URL.init(string:)) {
                        Link("Open pull request", destination: url)
                    }
                    if !snapshot.routingEnabled {
                        Text("Routing findings is currently disabled. You can still read them and open the pull request.")
                            .foregroundStyle(.secondary)
                    }
                    HStack {
                        Text("\(session.selected.count) selected").font(.headline)
                        Spacer()
                        Button("Select all remaining") { store.sessions[workItemId]?.selected = session.eligibleIds }
                        Button("Clear selection") { store.sessions[workItemId]?.selected = [] }
                    }
                    .disabled(session.busy || session.needsRefresh)
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 16) {
                            destinations(snapshot.destinations ?? [])
                            if snapshot.findings.isEmpty {
                                Text("No non-blocking findings in this review.").foregroundStyle(.secondary)
                            }
                            ForEach(snapshot.findings) { finding in
                                findingRow(finding, session: session)
                                Divider()
                            }
                        }
                        .padding(.trailing, 8)
                    }
                    HStack {
                        ForEach(ReviewFindingAction.allCases, id: \.self) { action in
                            Button(action.title) { onRoute(action) }.disabled(!session.canRoute)
                        }
                    }
                } else if !session.busy, let markdown = session.recordedMarkdown {
                    MarkdownViewerView(title: "Recorded findings", source: markdown)
                }
            }
        }
        .padding(24)
        .frame(minWidth: 680, idealWidth: 760, minHeight: 560, idealHeight: 760)
    }

    @ViewBuilder
    private func destinations(_ destinations: [ReviewFindingDestination]) -> some View {
        if !destinations.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                Text("Routed findings").font(.headline)
                ForEach(destinations) { destination in
                    HStack(alignment: .top) {
                        Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
                        VStack(alignment: .leading, spacing: 3) {
                            Button(destination.title) { onOpenItem(destination.workItemId) }
                                .buttonStyle(.link)
                            Text(destination.action == .fixInPr ? "Revision on this PR" : "Follow-up after merge")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            }
        }
    }

    private func findingRow(_ finding: SelectableReviewFinding, session: ReviewFindingRoutingStore.Session) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle(isOn: Binding(
                get: { session.selected.contains(finding.id) },
                set: { selected in
                    if selected { store.sessions[workItemId]?.selected.insert(finding.id) }
                    else { store.sessions[workItemId]?.selected.remove(finding.id) }
                }
            )) { EngineText(finding.title).font(.headline) }
            .toggleStyle(.checkbox)
            .disabled(finding.route != nil || session.busy || session.needsRefresh || session.snapshot?.routingEnabled != true)
            Text("\(finding.severity) · \(finding.confidence) confidence · \(finding.category)")
                .font(.caption).foregroundStyle(.secondary)
            Text([finding.file, finding.location].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: ": "))
                .font(.caption.monospaced()).textSelection(.enabled)
            EngineText(finding.detail).textSelection(.enabled)
            if let route = finding.route {
                Button("Routed to: \(route.destinationTitle)") { onOpenItem(route.destinationTaskId) }
                    .buttonStyle(.link)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Observe sheet state independently so opening findings does not invalidate the board.
struct ReviewFindingSheetPresenter: ViewModifier {
    let model: ChatViewModel
    @ObservedObject var store: ReviewFindingRoutingStore

    func body(content: Content) -> some View {
        content.sheet(isPresented: Binding(
            get: { store.presentedItemId != nil },
            set: { if !$0 { store.presentedItemId = nil } }
        )) {
            if let id = store.presentedItemId {
                ReviewFindingSheet(
                    store: store, workItemId: id,
                    onRoute: { store.route(id, action: $0, engine: model.engine) },
                    onReload: { store.reload(id, engine: model.engine) },
                    onOpenItem: { destination in
                        guard let productId = store.sessions[id]?.productId else { return }
                        store.presentedItemId = nil
                        if case .unreachable(let reason) = model.revealWorkCard(destination, productID: productId) {
                            model.workErrorMessage = "Couldn't open the routed work: \(reason)"
                        }
                    },
                    onClose: { store.presentedItemId = nil }
                )
            }
        }
    }
}
