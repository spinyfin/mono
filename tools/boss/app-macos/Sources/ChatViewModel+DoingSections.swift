import Foundation

/// Display order only. Membership arrives in the engine's live-worker board
/// payload; the app does not infer it from worker kinds or task/run status.
enum DoingSection: String, CaseIterable {
    case coding
    case reviewing
    case queued

    var title: String {
        switch self {
        case .coding: return "Coding"
        case .reviewing: return "Reviewing"
        case .queued: return "Queued"
        }
    }
}

extension ChatViewModel {
    /// Needs Attention (operator decisions, hidden when empty), then the
    /// engine's Coding / Reviewing membership, then Queued. A decision is a
    /// card the engine placed in Queued (no live worker) that is parked on an
    /// operator answer; the dispatcher never takes those, so they do not
    /// belong in the queue's order.
    static func doingSections(
        items: [WorkTask], membership: [String: DoingSection], dispatch: [String: QueuedDispatch] = [:]
    ) -> [WorkBoardSection] {
        // Any card awaiting an operator answer (including live-blocked
        // passthrough cards whose worker pane is still open) surfaces in
        // Needs Attention so every user-actionable card appears in one place.
        let decisions = items.filter(\.isAwaitingOperatorAnswer)
        let nonDecisions = items.filter { !$0.isAwaitingOperatorAnswer }
        // The engine defines absent keys as Queued. This also keeps cards
        // visible while connecting to an older engine or moving optimistically.
        let grouped = Dictionary(grouping: nonDecisions) { membership[$0.id] ?? .queued }
        var sections = [needsAttentionSection(items: decisions)].compactMap { $0 }
        for section in DoingSection.allCases {
            guard let rows = grouped[section], !rows.isEmpty else { continue }
            if section == .queued {
                if let queued = queuedSection(items: rows, dispatch: dispatch) {
                    sections.append(queued)
                }
                continue
            }
            sections.append(WorkBoardSection(
                id: "doing-\(section.rawValue)", title: section.title, items: rows,
                isCollapsible: true, defaultExpanded: true
            ))
        }
        return sections
    }
}
