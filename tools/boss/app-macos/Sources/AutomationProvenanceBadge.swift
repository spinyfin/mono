import SwiftUI

struct AutomationProvenancePresentation: Equatable {
    let automationID: String?
    let label: String
    let tooltip: String

    static func resolve(sourceID: String?, automations: [AppAutomation],
                        fetchState: AutomationsFetchState?) -> Self? {
        guard let sourceID else { return nil }
        if let automation = automations.first(where: { $0.id == sourceID }) {
            let label = "\(automation.shortLabel) · \(automation.name)"
            return Self(automationID: automation.id, label: label,
                        tooltip: "Created by \(label). Open on the Automations page.")
        }
        let label: String
        switch fetchState {
        case .loaded: label = "Created by a deleted automation"
        case .failed: label = "Automation unavailable"
        case .loading, nil: label = "Loading automation…"
        }
        return Self(automationID: nil, label: label, tooltip: label)
    }
}

struct AutomationProvenanceBadge: View {
    let presentation: AutomationProvenancePresentation
    var onOpen: (() -> Void)?

    var body: some View {
        Group {
            if presentation.automationID != nil {
                Button { onOpen?() } label: { badge }
                    .buttonStyle(.plain)
            } else {
                badge
            }
        }
        .help(presentation.tooltip)
        .accessibilityLabel(presentation.tooltip)
    }

    private var badge: some View {
        Label(presentation.label, systemImage: "wand.and.stars")
            .font(.caption2)
            .foregroundStyle(presentation.automationID == nil ? Color.secondary : .purple)
            .lineLimit(1)
            .truncationMode(.tail)
            .frame(maxWidth: 200, alignment: .leading)
    }
}

extension ChatViewModel {
    func automationProvenance(for task: WorkTask) -> AutomationProvenancePresentation? {
        .resolve(sourceID: task.sourceAutomationId,
                 automations: automationsByProductID[task.productID] ?? [],
                 fetchState: automationsFetchStateByProductID[task.productID])
    }

    /// Work-tree refreshes also refresh the names used on cards, even before
    /// the Automations page has been visited. Histories remain lazy.
    func refreshAutomationProvenance(for tasks: [WorkTask], productID: String) {
        guard isConnected, tasks.contains(where: { $0.sourceAutomationId != nil }) else { return }
        if case .loading = automationsFetchStateByProductID[productID] { return }
        guard automationsProvenanceFetchInFlight.insert(productID).inserted else { return }
        // The published state is left alone: a product with no state already
        // reads as loading, a loaded one keeps its names while it refetches, and
        // a failed one keeps its failure until the reply. Publishing a change
        // here would refresh every card on every work-tree update.
        engine.sendListAutomations(productId: productID)
    }

    func openSourceAutomation(for task: WorkTask) {
        guard let id = automationProvenance(for: task)?.automationID else { return }
        selectWorkProduct(task.productID)
        selectedAutomationID = id
        selectWorkCard(nil)
        setNavigationMode(.automations)
    }
}
