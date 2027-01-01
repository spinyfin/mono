import SwiftUI

/// One server-assembled timeline for the work item, revision family and PR.
struct WorkNavigatorHistory: View {
    let context: NavigatorDetailContext
    var initiallyExpandedEventID: String? = nil
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openURL) private var openURL
    private var model: ChatViewModel { context.model }

    private struct Value: Equatable {
        let state: WorkItemHistoryState
        let connected: Bool
    }

    var body: some View {
        let _ = NavigatorWorkCounters.shared.record(.historyBody)
        WorkPresentationContent(model: model, read: {
            Value(state: model.workItemHistories[context.root.id] ?? WorkItemHistoryState(), connected: model.isConnected)
        }) { value in
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    if value.state.loading {
                        ProgressView().controlSize(.small)
                        Text("Updating history…").foregroundStyle(.secondary)
                    } else if !value.connected {
                        Label("Offline · reconnect to update history", systemImage: "wifi.slash")
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Refresh", systemImage: "arrow.clockwise") { userRefresh() }
                        .buttonStyle(.borderless)
                        .disabled(!value.connected || value.state.loading)
                }
                .font(.callout)
                if value.state.historyDisabled {
                    Label("History is turned off in the engine.", systemImage: "clock.badge.exclamationmark")
                        .foregroundStyle(.secondary)
                    Text("History updates resume when history is enabled again.")
                        .font(.callout).foregroundStyle(.secondary)
                } else if let error = value.state.error {
                    Label("History could not be updated. Try refreshing.", systemImage: "exclamationmark.triangle")
                        .foregroundStyle(.orange)
                        .help(FriendlyDateProse.engine(error).text)
                }
                WorkItemRouteSection(model: model, workItemId: context.root.id)
                if let history = value.state.report {
                    WorkHistoryTimeline(history: history, initiallyExpandedEventID: initiallyExpandedEventID,
                        creationOrigin: { event in
                            guard let item = Self.creationItem(for: event, rootID: history.rootWorkItemId,
                                                              lookup: { model.task(withID: $0) }),
                                  item.provenance != nil else { return nil }
                            return WorkOriginView(provenance: item.provenance, createdAt: item.createdAt,
                                                  productID: item.productID, model: model, showsLabel: false)
                        }, openLink: open)
                        .opacity(value.state.error == nil ? 1 : 0.6)
                } else if !value.state.loading, value.connected, value.state.error == nil {
                    ContentUnavailableView("History has not loaded", systemImage: "clock",
                                           description: Text("Refresh to load this item's history."))
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .onChange(of: value.connected) { _, connected in if connected { refresh() } }
        }
        .id(context.root.id)
        .onAppear { refresh() }
    }

    static func creationItem(for event: WorkItemHistoryEvent, rootID: String,
                             lookup: (String) -> WorkTask?) -> WorkTask? {
        guard event.kind == "revision_created"
                || (event.kind == "work_item_created" && event.workItemId == rootID) else { return nil }
        return lookup(event.workItemId)
    }

    func refresh() { model.requestWorkItemHistory(context.root.id) }

    /// The Refresh button also re-reads the route section.
    func userRefresh() {
        refresh()
        model.refreshWorkItemRoutes(workItemId: context.root.id)
    }

    private func open(_ link: WorkItemHistoryLink, event: WorkItemHistoryEvent) {
        switch link.kind {
        case "transcript":
            if let target = link.transcriptTarget(requireJSON: true) {
                let taskId = target.workItemId ?? event.workItemId
                model.requestTranscriptSelection(taskId: taskId, executionId: target.executionId, runId: nil)
                openWindow(id: "transcript-viewer", value: TranscriptViewerRef(
                    taskId: taskId,
                    preselectExecutionId: target.executionId,
                    preselectRunId: nil
                ))
            } else {
                let executionId = event.metadata["execution_id"]?.text
                let runId = event.metadata["run_id"]?.text
                if let executionId {
                    model.requestTranscriptSelection(taskId: event.workItemId, executionId: executionId, runId: runId)
                }
                openWindow(id: "transcript-viewer", value: TranscriptViewerRef(
                    taskId: event.workItemId,
                    preselectExecutionId: executionId,
                    preselectRunId: runId
                ))
            }
        case "review_guide":
            model.openReviewGuide(versionId: link.target, rootTaskId: context.root.id)
        case "work_item":
            model.engine.sendRevealWorkItem(id: link.target)
        case "coordinator_chat", "thread":
            model.openCoordinatorConversation(target: link.target)
        case "origin", "pull_request":
            if let url = URL(string: link.target), let scheme = url.scheme, ["https", "http"].contains(scheme) { openURL(url) }
            else { model.engine.sendRevealWorkItem(id: link.target) }
        case "document":
            model.openWorkItemDoc(context.root)
        default: break
        }
    }
}
