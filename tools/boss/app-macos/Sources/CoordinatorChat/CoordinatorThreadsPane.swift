import SwiftUI

/// Product-scoped Threads pane at the top of `CoordinatorChatPanel`.
///
/// Collapses to nothing when the selected product has no threads (or the
/// engine's `coordinator_threads` kill switch is off). Open threads list
/// those waiting for a chat reply first, then running threads, then finished
/// threads with an unread result, newest-activity first within each group;
/// the list shows at most three whole rows and scrolls to the rest.
/// When only closed threads exist, a slim
/// bar keeps the "Closed" popover reachable.
struct CoordinatorThreadsPane: View {
    @ObservedObject var threads: CoordinatorThreadsModel
    /// Thread currently filtering the timeline, when one is selected.
    var selectedThreadID: String? = nil
    /// Owner tap on a pane row. Defaults to marking a reported thread seen.
    var onSelectThread: ((CoordinatorThreadSummary) -> Void)? = nil
    /// Reveals a linked project or work item in the board (canonical id).
    var onReveal: (String) -> Void = { _ in }

    @State private var showingClosed = false

    static let rowHeight: CGFloat = 38
    static let maxVisibleRows = 3
    static let closedBarHeight: CGFloat = 24

    /// Height of the scrolling thread list for `count` open threads.
    static func listHeight(forRowCount count: Int) -> CGFloat {
        CGFloat(min(count, maxVisibleRows)) * rowHeight
    }

    var body: some View {
        if threads.isPaneVisible {
            VStack(spacing: 0) {
                if threads.visibleThreads.isEmpty {
                    closedBar
                } else {
                    openThreads
                }
                if let error = threads.actionError {
                    errorRow(error)
                }
                Divider()
            }
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("coordinator-threads-pane")
        }
    }

    // MARK: - Open Threads

    private var openThreads: some View {
        VStack(spacing: 0) {
            if threads.closedCount > 0 {
                HStack {
                    Text("Threads")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(.secondary)
                    Spacer()
                    closedButton
                }
                .padding(.horizontal, 10)
                .frame(height: Self.closedBarHeight)
            }
            ScrollView {
                LazyVStack(spacing: 0) {
                    ForEach(threads.visibleThreads) { thread in
                        CoordinatorThreadRow(
                            thread: thread,
                            otherProducts: threads.otherProductSlugs(of: thread),
                            chips: thread.revealTargets.prefix(2).map { link in
                                CoordinatorThreadRow.Chip(
                                    id: link.targetId,
                                    label: threads.chipLabel(for: link),
                                    isProject: link.kind == .project
                                )
                            },
                            isSelected: thread.id == selectedThreadID,
                            onSelect: {
                                if let onSelectThread {
                                    onSelectThread(thread)
                                } else {
                                    threads.markSeen(thread)
                                }
                            },
                            onReveal: { id in
                                threads.markSeen(thread)
                                onReveal(id)
                            },
                            onClose: { threads.close(thread) }
                        )
                    }
                }
            }
            .scrollBounceBehavior(.basedOnSize)
            .frame(height: Self.listHeight(forRowCount: threads.visibleThreads.count))
        }
    }

    // MARK: - Closed Bar and Popover

    private var closedBar: some View {
        HStack(spacing: 6) {
            Text("No active threads")
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
            Text("·")
                .font(.system(size: 11))
                .foregroundStyle(.tertiary)
            closedButton
            Spacer()
        }
        .padding(.horizontal, 10)
        .frame(height: Self.closedBarHeight)
    }

    private var closedButton: some View {
        Button {
            showingClosed.toggle()
        } label: {
            Text("Closed (\(threads.closedCount))")
                .font(.system(size: 11, weight: .medium))
        }
        .buttonStyle(.plain)
        .foregroundStyle(Color.accentColor)
        .help("Search and reopen closed threads")
        .accessibilityIdentifier("coordinator-threads-closed-button")
        .popover(isPresented: $showingClosed, arrowEdge: .bottom) {
            CoordinatorClosedThreadsPopover(
                threads: threads,
                onSelectThread: onSelectThread
            )
        }
    }

    private func errorRow(_ message: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.system(size: 10))
                .foregroundStyle(.orange)
            Text(message)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .lineLimit(2)
            Spacer(minLength: 4)
            Button {
                threads.dismissActionError()
            } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 9, weight: .semibold))
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .help("Dismiss")
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 4)
        .accessibilityIdentifier("coordinator-threads-error")
    }
}

// MARK: - Row

struct CoordinatorThreadRow: View {
    struct Chip: Identifiable, Equatable {
        let id: String
        let label: String
        let isProject: Bool
    }

    let thread: CoordinatorThreadSummary
    /// Slugs of the other products this thread belongs to, for `+ <slug>`.
    let otherProducts: [String]
    let chips: [Chip]
    var isSelected = false
    var onSelect: () -> Void = {}
    var onReveal: (String) -> Void = { _ in }
    var onClose: () -> Void = {}

    private static let maxProductPills = 2

    var body: some View {
        HStack(spacing: 8) {
            glyph
                .frame(width: 16, height: 16)
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 5) {
                    Text(thread.title)
                        .font(.system(size: 12, weight: thread.hasUnreadReport ? .semibold : .medium))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    ForEach(Array(otherProducts.prefix(Self.maxProductPills)), id: \.self) { slug in
                        productPill("+ \(slug)")
                    }
                    if otherProducts.count > Self.maxProductPills {
                        productPill("+\(otherProducts.count - Self.maxProductPills)")
                    }
                }
                if !thread.statusLine.isEmpty {
                    Text(thread.statusLine)
                        .font(.system(size: 11))
                        .foregroundStyle(thread.needsAttention ? Color.orange : Color.secondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            ForEach(chips) { chip in
                Button {
                    onReveal(chip.id)
                } label: {
                    HStack(spacing: 3) {
                        Image(systemName: chip.isProject ? "folder" : "checklist")
                            .font(.system(size: 9))
                        Text(chip.label)
                            .font(.system(size: 10, weight: .medium))
                    }
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(Color.accentColor.opacity(0.14)))
                    .foregroundStyle(Color.accentColor)
                }
                .buttonStyle(.plain)
                .help(chip.isProject ? "Reveal project \(chip.label)" : "Reveal work item \(chip.label)")
                .accessibilityIdentifier("coordinator-thread-reveal-\(chip.id)")
            }
            Button(action: onClose) {
                Image(systemName: "xmark")
                    .font(.system(size: 9, weight: .semibold))
                    .frame(width: 16, height: 16)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .help("Close thread")
            .accessibilityIdentifier("coordinator-thread-close-\(thread.id)")
        }
        .padding(.horizontal, 10)
        .frame(height: CoordinatorThreadsPane.rowHeight)
        .background(isSelected ? Color.accentColor.opacity(0.12) : Color.clear)
        .contentShape(Rectangle())
        .onTapGesture(perform: onSelect)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("coordinator-thread-row-\(thread.id)")
    }

    /// A chat reply the owner owes beats everything; board question cards
    /// stay on their work items. Then running work, unread reports,
    /// project-scale efforts, and read reports.
    @ViewBuilder
    private var glyph: some View {
        if thread.awaitingOwnerReply {
            Image(systemName: "questionmark.circle.fill")
                .foregroundStyle(.orange)
                .help("Waiting for a reply")
        } else if thread.needsAttention {
            Image(systemName: "exclamationmark.circle.fill")
                .foregroundStyle(.orange)
                .help("Needs attention")
        } else if thread.status == .reported {
            Image(systemName: thread.hasUnreadReport ? "checkmark.circle.fill" : "checkmark.circle")
                .foregroundStyle(thread.hasUnreadReport ? Color.green : Color.secondary)
                .overlay(alignment: .topTrailing) {
                    if thread.hasUnreadReport {
                        Circle()
                            .fill(Color.accentColor)
                            .frame(width: 6, height: 6)
                            .offset(x: 3, y: -3)
                            .accessibilityIdentifier("coordinator-thread-unread-\(thread.id)")
                    }
                }
                .help(thread.hasUnreadReport ? "Reported · unread" : "Reported")
        } else if thread.isProjectBacked {
            Image(systemName: "folder.fill")
                .foregroundStyle(.secondary)
                .help("Ongoing effort")
        } else {
            ProgressView()
                .controlSize(.mini)
                .help("Running")
        }
    }

    private func productPill(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 9, weight: .medium))
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .background(Capsule().fill(Color.secondary.opacity(0.16)))
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .fixedSize()
    }
}

// MARK: - Closed Popover

/// Searchable list of resolved, closed, and expired threads, each with a
/// Reopen action.
struct CoordinatorClosedThreadsPopover: View {
    @ObservedObject var threads: CoordinatorThreadsModel
    var onSelectThread: ((CoordinatorThreadSummary) -> Void)? = nil
    @State private var search: String

    private static let searchDebounce: Duration = .milliseconds(250)

    init(
        threads: CoordinatorThreadsModel,
        initialSearch: String = "",
        onSelectThread: ((CoordinatorThreadSummary) -> Void)? = nil
    ) {
        self.threads = threads
        self.onSelectThread = onSelectThread
        _search = State(initialValue: initialSearch)
    }

    var body: some View {
        let results = threads.closedThreads(matching: search)
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                TextField("Search closed threads", text: $search)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                    .accessibilityIdentifier("coordinator-threads-closed-search")
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .background(RoundedRectangle(cornerRadius: 6).fill(Color.primary.opacity(0.06)))

            if results.isEmpty {
                Text(search.trimmingCharacters(in: .whitespaces).isEmpty
                    ? "No closed threads"
                    : "No closed threads match “\(search)”")
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.vertical, 6)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(results) { thread in
                            closedRow(thread)
                        }
                    }
                }
                .frame(height: min(CGFloat(results.count), 5.5) * Self.rowHeight)
            }
        }
        .padding(10)
        .frame(width: 340)
        .task(id: Self.refreshKey(productId: threads.selectedProductId, search: search)) {
            // Debounce typing; the first pass (empty or restored search) runs
            // immediately so the list is fresh when the popover opens. The
            // product id is part of the task identity so a switch while the
            // popover is open refetches the new product's closed threads.
            if !search.isEmpty {
                try? await Task.sleep(for: Self.searchDebounce)
                guard !Task.isCancelled else { return }
            }
            threads.refreshClosed(search: search)
        }
        .accessibilityIdentifier("coordinator-threads-closed-popover")
    }

    private static let rowHeight: CGFloat = 40

    private func closedRow(_ thread: CoordinatorThreadSummary) -> some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 1) {
                Text(thread.title)
                    .font(.system(size: 12, weight: .medium))
                    .lineLimit(1)
                Text(detail(for: thread))
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .help(Self.timestampHelp(for: thread) ?? "")
            }
            Spacer(minLength: 4)
            Button("Reopen") {
                threads.reopen(thread)
            }
            .controlSize(.small)
            .accessibilityIdentifier("coordinator-thread-reopen-\(thread.id)")
        }
        .frame(height: Self.rowHeight)
        .contentShape(Rectangle())
        .onTapGesture {
            onSelectThread?(thread)
        }
        .accessibilityIdentifier("coordinator-thread-closed-row-\(thread.id)")
    }

    private func detail(for thread: CoordinatorThreadSummary) -> String {
        let endedMs = thread.closedAtMs ?? thread.lastActivityAtMs
        var parts = [thread.status.archivedLabel]
        if endedMs > 0, let relative = FriendlyDate.relative(epochSeconds: Int64(endedMs / 1_000)) {
            parts.append(relative)
        }
        if !thread.statusLine.isEmpty {
            parts.append(thread.statusLine)
        }
        return parts.joined(separator: " · ")
    }

    static func timestampHelp(for thread: CoordinatorThreadSummary) -> String? {
        let endedMs = thread.closedAtMs ?? thread.lastActivityAtMs
        guard endedMs > 0 else { return nil }
        return FriendlyDate.absolute(epochSeconds: Int64(endedMs / 1_000))
    }

    static func refreshKey(productId: String?, search: String) -> String {
        "\(productId ?? "")\u{1e}\(search)"
    }
}
