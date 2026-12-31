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

    /// Opens a run when a member whose details were already open folds into it,
    /// so the reader keeps seeing what they had opened without reopening it.
    func revealFoldedOpenMembers(in runIDs: [String: String], previousRunIDs: [String: String]) {
        for (memberID, runID) in runIDs {
            guard previousRunIDs[memberID] != runID else { continue }
            if calls[memberID] == true {
                runs[runID] = true
            }
        }
    }

    /// Store-backed binding for a single call or thought row, whether pinned
    /// on its own or listed inside an expanded run.
    func binding(
        forCall id: String,
        entryID: String? = nil,
        default fallback: Bool = false,
        control: CoordinatorChatTailFollowControl? = nil
    ) -> Binding<Bool> {
        let scrollID = entryID ?? id
        return Binding(
            get: { [self] in self.isCallOpen(id, default: fallback) },
            set: { [self] open in
                setCoordinatorChatMessageExpanded(
                    open, current: self.isCallOpen(id, default: fallback), entryID: scrollID,
                    expansionKey: entryID.map { "run-member:\($0):\(id)" }, control: control
                ) { self.setCallOpen(id, $0) }
            }
        )
    }

    /// Store-backed binding for a tool run header. A one-call run reads and
    /// writes the call's own open state and also records the run open so it
    /// stays open when a second call joins.
    func binding(
        forRun run: CoordinatorChatToolRun,
        default fallback: Bool = false,
        control: CoordinatorChatTailFollowControl? = nil
    ) -> Binding<Bool> {
        let loneID: String? = if run.members.count == 1, case .toolCall = run.members[0].item.kind {
            run.members[0].id
        } else {
            nil
        }
        let id = run.id
        return Binding(
            get: { [self] in
                if let loneID { return self.isCallOpen(loneID, default: fallback) }
                return self.isRunOpen(id, default: fallback)
            },
            set: { [self] open in
                let current = loneID.map { self.isCallOpen($0, default: fallback) }
                    ?? self.isRunOpen(id, default: fallback)
                setCoordinatorChatMessageExpanded(
                    open, current: current, entryID: id, control: control
                ) { next in
                    self.setRunOpen(id, next)
                    if let loneID { self.setCallOpen(loneID, next) }
                }
            }
        )
    }

    struct ListedMembers {
        let members: [CoordinatorChatToolRun.Member]
        let remaining: Int
    }

    func limit(for runID: String) -> Int {
        limits[runID] ?? Self.pageSize
    }

    /// Returns the first `limit` members plus any later members whose open
    /// state is set (in order), and the count of hidden closed members left.
    func listedMembers(for run: CoordinatorChatToolRun) -> ListedMembers {
        let pageLimit = limit(for: run.id)
        let prefix = run.members.prefix(pageLimit)
        let tail = run.members.dropFirst(pageLimit)
        var members = Array(prefix)
        var remaining = 0
        for member in tail {
            if calls[member.id] == true {
                members.append(member)
            } else {
                remaining += 1
            }
        }
        return ListedMembers(members: members, remaining: remaining)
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

extension CoordinatorChatToolRunExpansion: Equatable {
    nonisolated static func == (lhs: CoordinatorChatToolRunExpansion, rhs: CoordinatorChatToolRunExpansion) -> Bool {
        lhs === rhs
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
        expansion.binding(forRun: run, default: startsExpanded, control: tailFollow)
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
            let model = CoordinatorChatToolHeading(tool)
            return "\(model.title), \(model.statusLabel)"
        }
        .joined(separator: "; ")
    }

    private var callList: some View {
        let listed = expansion.listedMembers(for: run)
        return VStack(alignment: .leading, spacing: 0) {
            ForEach(listed.members, id: \.id) { member in
                switch member.item.kind {
                case let .toolCall(tool):
                    CoordinatorChatToolRow(tool: tool, expansion: callBinding(member.id), isListed: true)
                case let .thought(thought):
                    CoordinatorChatThoughtRow(thought: thought, expansion: callBinding(member.id), isListed: true)
                default:
                    EmptyView()
                }
            }
            if listed.remaining > 0 {
                Button("Show \(min(listed.remaining, CoordinatorChatToolRunExpansion.morePageSize)) more (\(listed.remaining) left)") {
                    tailFollow?.pauseFollowing()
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
        expansion.binding(forCall: id, entryID: run.id, default: startsExpanded, control: tailFollow)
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
