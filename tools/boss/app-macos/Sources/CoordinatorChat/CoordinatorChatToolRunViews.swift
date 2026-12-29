import SwiftUI

// MARK: - Open State

/// What the reader has opened in tool runs. Held by the conversation's model,
/// not by the rows: lazy stacks discard row state, and a run's row is redrawn
/// as calls arrive.
@MainActor
@Observable
final class CoordinatorChatToolRunExpansion {
    /// Calls listed when a run is first opened, so a run of several hundred
    /// does not build several hundred rows.
    nonisolated static let pageSize = 50
    nonisolated static let morePageSize = 100

    private var runs: [String: Bool] = [:]
    private var calls: [String: Bool] = [:]
    private var limits: [String: Int] = [:]

    func isRunOpen(_ id: String, default fallback: Bool = false) -> Bool {
        runs[id] ?? fallback
    }

    func setRunOpen(_ id: String, _ open: Bool) {
        runs[id] = open
    }

    func isCallOpen(_ id: String, default fallback: Bool = false) -> Bool {
        calls[id] ?? fallback
    }

    func setCallOpen(_ id: String, _ open: Bool) {
        calls[id] = open
    }

    func limit(for runID: String) -> Int {
        limits[runID] ?? Self.pageSize
    }

    func showMore(_ runID: String) {
        limits[runID] = limit(for: runID) + Self.morePageSize
    }

    func reset() {
        runs = [:]
        calls = [:]
        limits = [:]
    }
}

private struct CoordinatorChatToolRunExpansionKey: EnvironmentKey {
    static let defaultValue: CoordinatorChatToolRunExpansion? = nil
}

extension EnvironmentValues {
    var coordinatorChatToolRunExpansion: CoordinatorChatToolRunExpansion? {
        get { self[CoordinatorChatToolRunExpansionKey.self] }
        set { self[CoordinatorChatToolRunExpansionKey.self] = newValue }
    }
}

// MARK: - Run Row

/// One quiet line for a run of calls, opening to the calls in order.
struct CoordinatorChatToolRunView: View {
    let run: CoordinatorChatToolRun

    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @Environment(\.coordinatorChatToolRunExpansion) private var shared
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollow
    /// For a row shown outside a conversation that keeps open state.
    @State private var local = CoordinatorChatToolRunExpansion()

    private var expansion: CoordinatorChatToolRunExpansion { shared ?? local }

    /// The one call of a run that has nothing else to list.
    private var loneCall: CoordinatorChatToolCallItem? {
        guard run.members.count == 1, case let .toolCall(tool) = run.members[0].item.kind else { return nil }
        return tool
    }

    private var isOpen: Binding<Bool> {
        let store = expansion
        let id = run.id
        let fallback = startsExpanded
        let control = tailFollow
        return Binding(
            get: { store.isRunOpen(id, default: fallback) },
            set: { open in
                setCoordinatorChatMessageExpanded(
                    open, current: store.isRunOpen(id, default: fallback), entryID: id, control: control
                ) { store.setRunOpen(id, $0) }
            }
        )
    }

    var body: some View {
        let summary = CoordinatorChatToolRunSummary(run)
        let lone = loneCall.map(CoordinatorChatToolPresentation.init)
        let isExpandable = lone?.isExpandable ?? true
        VStack(alignment: .leading, spacing: 2) {
            FullRowDisclosureHeader(isExpanded: isOpen, isExpandable: isExpandable) {
                Text(Self.styled(summary))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(lone == nil ? 2 : 1)
                    .truncationMode(lone == nil ? .tail : .middle)
                    .multilineTextAlignment(.leading)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("coordinator-chat-tool-run")
            .accessibilityLabel(summary.sentence)
            .accessibilityCustomContent("Calls", callDescriptions)

            if isExpandable, isOpen.wrappedValue {
                if let lone {
                    CoordinatorChatToolDetails(model: lone)
                        .padding(.leading, 16)
                        .padding(.top, 4)
                } else {
                    callList
                }
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, CoordinatorChatToolRow.rowPadding)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var callDescriptions: String {
        run.members.compactMap { member -> String? in
            guard case let .toolCall(tool) = member.item.kind else { return nil }
            let model = CoordinatorChatToolPresentation(tool)
            return "\(model.title), \(model.statusLabel)"
        }
        .joined(separator: "; ")
    }

    private var callList: some View {
        let limit = expansion.limit(for: run.id)
        let remaining = run.members.count - limit
        return VStack(alignment: .leading, spacing: 0) {
            ForEach(run.members.prefix(limit), id: \.id) { member in
                switch member.item.kind {
                case let .toolCall(tool):
                    CoordinatorChatToolRow(tool: tool, expansion: callBinding(member.id), isListed: true)
                case let .thought(thought):
                    CoordinatorChatThoughtRow(thought: thought, expansion: callBinding(member.id), isListed: true)
                default:
                    EmptyView()
                }
            }
            if remaining > 0 {
                Button("Show \(min(remaining, CoordinatorChatToolRunExpansion.morePageSize)) more (\(remaining) left)") {
                    tailFollow?.willExpandMessage(run.id)
                    expansion.showMore(run.id)
                }
                .buttonStyle(.plain)
                .font(.caption)
                .foregroundStyle(Color.accentColor)
                .padding(.horizontal, 10)
                .padding(.vertical, 3)
                .accessibilityIdentifier("coordinator-chat-tool-run-more")
            }
        }
        .padding(.leading, 6)
    }

    private func callBinding(_ id: String) -> Binding<Bool> {
        let store = expansion
        let fallback = startsExpanded
        let control = tailFollow
        let runID = run.id
        return Binding(
            get: { store.isCallOpen(id, default: fallback) },
            set: { open in
                setCoordinatorChatMessageExpanded(
                    open, current: store.isCallOpen(id, default: fallback), entryID: runID, control: control
                ) { store.setCallOpen(id, $0) }
            }
        )
    }

    /// Only the numbers and failures stand out.
    private static func styled(_ summary: CoordinatorChatToolRunSummary) -> AttributedString {
        summary.segments.reduce(into: AttributedString()) { result, segment in
            var piece = AttributedString(segment.text)
            switch segment.style {
            case .plain:
                break
            case .count:
                piece.foregroundColor = .primary
                piece.font = .caption.weight(.semibold)
            case .failure:
                piece.foregroundColor = .red
                piece.font = .caption.weight(.semibold)
            case .notRun:
                piece.foregroundColor = .orange
            }
            result += piece
        }
    }
}
