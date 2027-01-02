import SwiftUI

/// Shared Origin presentation for details, card popovers and History's creation event.
struct WorkOriginView: View, @MainActor Equatable {
    let provenance: WorkProvenance?
    let createdAt: String
    let productID: String
    let model: ChatViewModel
    var showsLabel = true
    @Environment(\.openURL) private var openURL
    @Environment(\.openWindow) private var openWindow
    @State private var digest: DigestSelection?

    private struct DigestSelection: Identifiable { let id: String }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.provenance == rhs.provenance && lhs.createdAt == rhs.createdAt
            && lhs.productID == rhs.productID && lhs.model === rhs.model && lhs.showsLabel == rhs.showsLabel
    }

    var presentation: WorkOriginPresentation {
        WorkOriginPresentation(provenance: provenance, createdAt: createdAt)
    }

    var body: some View {
        let value = presentation
        VStack(alignment: .leading, spacing: 4) {
            Text(attributed(value))
                .fixedSize(horizontal: false, vertical: true)
                .environment(\.openURL, OpenURLAction { url in
                    guard url.scheme == "boss-origin", let index = Int(url.lastPathComponent),
                          value.segments.indices.contains(index), let target = value.segments[index].target else { return .discarded }
                    open(target)
                    return .handled
                })
            HStack(spacing: 6) {
                Text(FriendlyDate.format(value.createdAt, includeTodayLabel: true) ?? "Creation time unavailable")
                    .help(FriendlyDate.absolute(value.createdAt) ?? "Creation time unavailable")
                if value.availability == "recovered" {
                    Text("· Recovered from recorded activity")
                } else if value.availability == "unavailable" {
                    Text("· Some source details are unavailable")
                }
            }
            .foregroundStyle(.secondary)
            if let reason = value.reason, !reason.isEmpty {
                DisclosureGroup("Why this was created") {
                    Text(reason).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                .disclosureGroupStyle(.fullRow)
            }
        }
        .font(.caption)
        .help(value.tooltip())
        .accessibilityIdentifier("work-origin")
        .sheet(item: $digest) { selection in
            WorkOriginDigestView(model: model, eventID: selection.id)
        }
    }

    private func attributed(_ value: WorkOriginPresentation) -> AttributedString {
        var result = AttributedString(showsLabel ? value.labelPrefix : "")
        for (index, segment) in value.segments.enumerated() {
            var text = AttributedString(segment.text)
            if segment.target != nil { text.link = URL(string: "boss-origin://source/\(index)") }
            result.append(text)
        }
        return result
    }

    private func open(_ target: WorkOriginTarget) {
        switch target {
        case .workItem, .automation, .idea, .project:
            model.revealWorkOrigin(target, productID: productID)
        case .web(let url): openURL(url)
        case .digest(let id): digest = DigestSelection(id: id)
        case .execution(let id, let itemID):
            model.requestTranscriptSelection(taskId: itemID, executionId: id, runId: nil)
            openWindow(id: "transcript-viewer", value: TranscriptViewerRef(taskId: itemID, preselectExecutionId: id))
        case .coordinatorChat(let target):
            model.openCoordinatorConversation(target: target)
        }
    }
}

extension ChatViewModel {
    func revealWorkOrigin(_ target: WorkOriginTarget, productID: String) {
        switch target {
        case .coordinatorChat(let target):
            openCoordinatorConversation(target: target)
        case .workItem(let id): engine.sendRevealWorkItem(id: id)
        case .automation(let id):
            selectWorkProduct(productID)
            selectedAutomationID = id
            selectWorkCard(nil)
            setNavigationMode(.automations)
        case .idea(let id):
            selectWorkProduct(productID)
            setNavigationMode(.ideas)
            selectIdea(id)
        case .project(let id):
            focusProjectBoard(id, productID: productID)
        default: break
        }
    }
}
