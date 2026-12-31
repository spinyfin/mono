import SwiftUI

// ===========================================================================
// Shared revision-chain grouping algorithm for [[TranscriptViewerView]] and
// [[AttachmentViewerView]]: both group a flat list of chain-scoped rows
// (executions, attachments) by the task that owns them, labelled "Original"
// / "R<seq>" / "Revision". Extracted so the two viewers over the same chain
// structurally cannot disagree about labelling — see AttachmentViewerView's
// header doc comment.
// ===========================================================================

/// Conformance required to run [[revisionChainGroups(_:rootTaskId:)]] over a
/// flat list of chain-scoped rows.
protocol RevisionChainItem: Identifiable {
    /// The task/chore id this row is filed under — the chain root's id for
    /// rows contributed before any revision, or a revision task's own id.
    var workItemId: String { get }
}

/// One task's worth of chain-scoped rows, labelled for display. Generic
/// replacement for the former `ExecutionGroup` / `AttachmentGroup` pair.
struct RevisionChainGroup<Item: RevisionChainItem>: Identifiable {
    let taskId: String
    /// Human-readable label: "Original" for the chain root, "R1", "R2", …
    /// for revision tasks in sequence order, or "" when the whole list is
    /// from the chain root (the common pre-revision case — callers should
    /// render an unlabelled section in that case).
    let label: String
    let items: [Item]

    var id: String { taskId }
}

/// Groups `items` by `workItemId`, ordered root-first then by revision
/// sequence, and labelled "Original" / "R<seq>" / "Revision". Returns a
/// single unnamed group when every item is from `rootTaskId` itself.
func revisionChainGroups<Item: RevisionChainItem>(
    _ items: [Item],
    rootTaskId: String,
    revisions: [WorkTask]
) -> [RevisionChainGroup<Item>] {
    guard !items.isEmpty else { return [] }

    // Partition by workItemId while preserving the chronological order
    // within each bucket. The chain root's rows always go first; revision
    // buckets follow in revisionSeq order.
    var byTask: [String: [Item]] = [:]
    for item in items {
        byTask[item.workItemId, default: []].append(item)
    }

    // Build the ordered task list: root first, then revisions by seq.
    var orderedTaskIds: [String] = [rootTaskId]
    orderedTaskIds.append(contentsOf: revisions.map { $0.id })
    // Append any task ids not covered above (defensive, shouldn't happen).
    for taskId in byTask.keys where !orderedTaskIds.contains(taskId) {
        orderedTaskIds.append(taskId)
    }

    let hasRevisionItems = orderedTaskIds.dropFirst().contains {
        byTask[$0] != nil
    }

    return orderedTaskIds.compactMap { taskId -> RevisionChainGroup<Item>? in
        guard let rows = byTask[taskId], !rows.isEmpty else { return nil }
        let label: String
        if taskId == rootTaskId {
            label = hasRevisionItems ? "Original" : ""
        } else {
            let seq = revisions.first(where: { $0.id == taskId })?.revisionSeq
            label = seq.map { "R\($0)" } ?? "Revision"
        }
        return RevisionChainGroup(taskId: taskId, label: label, items: rows)
    }
}

// MARK: - ExecutionRow

/// Renders one row of the transcript viewer's execution list.
struct ExecutionRow: View {
    let exec: ExecutionVM

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(exec.kindLabel)
                    .font(.headline)
                    .lineLimit(1)
                Spacer()
                statusBadge
            }
            Text(runtimeLabel)
                .font(.caption)
                .foregroundStyle(.secondary)
            if let start = startedText {
                Text(start)
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
        }
        .padding(.vertical, 2)
    }

    private var runtimeLabel: String {
        guard let driver = exec.driver?.trimmingCharacters(in: .whitespacesAndNewlines), !driver.isEmpty else {
            return "Runtime: not recorded"
        }
        let model = exec.model?.trimmingCharacters(in: .whitespacesAndNewlines)
        let effort = exec.effortLevel?.trimmingCharacters(in: .whitespacesAndNewlines)
        return [
            driver,
            (model?.isEmpty == false ? model! : "model not recorded"),
            "effort " + (effort?.isEmpty == false ? effort! : "not set")
        ].joined(separator: " · ")
    }

    private var statusBadge: some View {
        Text(exec.status.capitalized)
            .font(.caption2)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(statusColor.opacity(0.15))
            .foregroundStyle(statusColor)
            .clipShape(Capsule())
    }

    private var statusColor: Color {
        switch exec.status {
        case "succeeded": .green
        case "running": .blue
        case "failed": .red
        case "abandoned": .orange
        case "pending": .yellow
        default: .secondary
        }
    }

    /// The parsed start time (decoded once in `parseExecutionVM`) as a local
    /// short date/time; an unparseable raw value is shown verbatim.
    var startedText: String? {
        if let date = exec.startedDate { return AttachmentDateFormatting.format(date) }
        return exec.startedAt
    }
}

// MARK: - TranscriptViewerView

/// Master/detail transcript viewer: execution list on the left, transcript
/// placeholder on the right. The lazy segment renderer is task 4; this task
/// delivers the window skeleton, EngineClient wiring, and execution list.
struct TranscriptViewerView: View {
    let ref: TranscriptViewerRef
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        TranscriptViewerWindowHost(model: chatModel, ref: ref).equatable()
    }
}

private struct TranscriptViewerWindowHost: View, @MainActor Equatable {
    let model: ChatViewModel
    let ref: TranscriptViewerRef
    @StateObject private var scope: WindowScopedModel

    init(model: ChatViewModel, ref: TranscriptViewerRef) {
        self.model = model
        self.ref = ref
        _scope = StateObject(wrappedValue: WindowScopedModel(model: model))
    }

    var body: some View {
        TranscriptViewerWindowContent(ref: ref)
            .environmentObject(scope)
            .background(
                WindowVisibilityProbe { visible in scope.setWindowVisible(visible) }
                    .frame(width: 0, height: 0)
                    .allowsHitTesting(false)
            )
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.ref == rhs.ref
    }
}

private struct TranscriptViewerWindowContent: View {
    let ref: TranscriptViewerRef

    @EnvironmentObject private var windowModel: WindowScopedModel
    private var chatModel: ChatViewModel { windowModel.model }
    @State private var selectedExecutionId: String?
    @State private var selectedRunId: String?
    @State private var selectedRunExecutionId: String?
    /// Identifies this window to `ChatViewModel` as a consumer of the task's
    /// execution history; see `WorkCardPopoverView.executionsConsumerToken`.
    @State private var executionsConsumerToken = UUID()

    private var executions: [ExecutionVM] {
        chatModel.executionsByTaskID[ref.taskId] ?? []
    }

    private var isLoading: Bool {
        chatModel.executionsByTaskID[ref.taskId] == nil && loadFailureReason == nil
    }

    private var loadFailureReason: String? {
        chatModel.executionsLoadFailureByTaskID[ref.taskId]
    }

    /// Executions grouped by task. Returns a single unnamed group when the
    /// list is entirely from the chain root (the common pre-revision case),
    /// and multiple labelled groups when revisions contributed executions.
    /// See [[revisionChainGroups(_:rootTaskId:revisions:)]].
    private var executionGroups: [RevisionChainGroup<ExecutionVM>] {
        revisionChainGroups(
            executions,
            rootTaskId: ref.taskId,
            revisions: chatModel.allRevisions(forParentTaskID: ref.taskId)
        )
    }

    var body: some View {
        NavigationSplitView {
            executionList
                .navigationSplitViewColumnWidth(min: 220, ideal: 260, max: 320)
        } detail: {
            transcriptDetail
        }
        .onAppear {
            chatModel.beginExecutionsConsumer(taskID: ref.taskId, token: executionsConsumerToken)
            applyInitialOrPendingSelection()
        }
        .onDisappear {
            chatModel.endExecutionsConsumer(taskID: ref.taskId, token: executionsConsumerToken)
        }
        .onChange(of: ref.preselectExecutionId) { _, _ in applyInitialOrPendingSelection() }
        .onChange(of: ref.preselectRunId) { _, _ in applyInitialOrPendingSelection() }
        .onChange(of: chatModel.pendingTranscriptSelectionByTaskID[ref.taskId]) { _, pending in
            guard pending != nil else { return }
            consumeAndApplyPendingSelection()
        }
        .onChange(of: selectedExecutionId) { _, newValue in
            if let execId = newValue {
                if execId != selectedRunExecutionId {
                    selectedRunId = nil
                    selectedRunExecutionId = nil
                }
                chatModel.loadTranscript(executionId: execId, runId: selectedRunId)
            }
        }
        .navigationTitle("Transcripts")
    }

    private func applyInitialOrPendingSelection() {
        if consumeAndApplyPendingSelection() { return }
        guard let preselect = ref.preselectExecutionId else { return }
        applySelection(executionId: preselect, runId: ref.preselectRunId)
    }

    @discardableResult
    private func consumeAndApplyPendingSelection() -> Bool {
        guard let pending = chatModel.consumePendingTranscriptSelection(taskId: ref.taskId) else {
            return false
        }
        applySelection(executionId: pending.executionId, runId: pending.runId)
        return true
    }

    private func applySelection(executionId: String, runId: String?) {
        selectedExecutionId = executionId
        selectedRunId = runId
        selectedRunExecutionId = runId != nil ? executionId : nil
        chatModel.loadTranscript(executionId: executionId, runId: runId)
    }

    // MARK: Left pane — execution list

    @ViewBuilder
    private var executionList: some View {
        Group {
            if let reason = loadFailureReason {
                ContentUnavailableView {
                    Label("Couldn't Load Executions", systemImage: "exclamationmark.triangle")
                } description: {
                    Text(reason)
                } actions: {
                    Button("Retry") { chatModel.loadExecutions(taskId: ref.taskId) }
                }
            } else if isLoading {
                VStack {
                    Spacer()
                    ProgressView()
                    Spacer()
                }
            } else if executions.isEmpty {
                ContentUnavailableView(
                    "No Executions",
                    systemImage: "clock.arrow.trianglehead.counterclockwise.rotate.90",
                    description: Text("This task has not been run yet.")
                )
            } else {
                let groups = executionGroups
                List(selection: $selectedExecutionId) {
                    ForEach(groups) { group in
                        if group.label.isEmpty {
                            ForEach(group.items) { exec in
                                ExecutionRow(exec: exec).tag(exec.id)
                            }
                        } else {
                            Section(group.label) {
                                ForEach(group.items) { exec in
                                    ExecutionRow(exec: exec).tag(exec.id)
                                }
                            }
                        }
                    }
                }
            }
        }
        .navigationTitle("Executions")
    }

    // MARK: Right pane — transcript

    @ViewBuilder
    private var transcriptDetail: some View {
        if let execId = selectedExecutionId {
            switch chatModel.transcriptState(executionId: execId, runId: selectedRunId) {
            case .loaded(let doc):
                TranscriptView(
                    doc: doc,
                    onRefresh: { chatModel.refreshTranscript(executionId: execId, runId: selectedRunId) }
                )
                .navigationTitle(transcriptTitle(for: execId))
                .task(id: doc.isLive) {
                    guard doc.isLive else { return }
                    while !Task.isCancelled {
                        try? await Task.sleep(for: .seconds(5))
                        guard !Task.isCancelled else { return }
                        chatModel.refreshTranscript(executionId: execId, runId: selectedRunId)
                    }
                }
            case .unavailable(let reason):
                ContentUnavailableView {
                    Label("Transcript Unavailable", systemImage: "doc.questionmark")
                } description: {
                    Text(reason)
                }
            case .loading, .none:
                VStack {
                    Spacer()
                    ProgressView()
                    Spacer()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        } else {
            ContentUnavailableView(
                "No Execution Selected",
                systemImage: "text.bubble",
                description: Text("Select an execution from the list to view its transcript.")
            )
        }
    }

    private func transcriptTitle(for execId: String) -> String {
        guard let exec = executions.first(where: { $0.id == execId }) else {
            return "Transcript"
        }
        return exec.kind.replacingOccurrences(of: "_", with: " ").capitalized
    }
}
